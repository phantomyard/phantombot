//! Screen 5 — the Doctor screen (`src/tui/screens/Doctor.tsx` +
//! `src/tui/doctorChecklist.ts`), R8.
//!
//! Renders the doctor report as a grouped checklist (CORE / CHANNELS /
//! INTEGRATIONS) plus the live `/status` rows, over a flat scroll window.
//! The checklist is a pure function of the report so the CLI and the TUI
//! cannot disagree about the health of the same box. The golden
//! `app/tui-frames/doctor.txt` (100x40) is the contract.

use super::canvas::{Canvas, Style};
use super::frame::{draw_frame, rule, FooterKey, FrameSpec, FRAME_CHROME_ROWS};
use super::layout::truncate;
use super::theme::*;

/// Label column width (`LABEL_COLS` in `Doctor.tsx`).
pub const LABEL_COLS: usize = 22;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Platform {
    Linux,
    Darwin,
    Windows,
    Unsupported,
}

impl Platform {
    /// `currentPlatform()` in `src/lib/platform.ts`: the OS this binary runs
    /// on, narrowed to the four the TUI branches on.
    pub fn current() -> Platform {
        if cfg!(target_os = "linux") {
            Platform::Linux
        } else if cfg!(target_os = "macos") {
            Platform::Darwin
        } else if cfg!(target_os = "windows") {
            Platform::Windows
        } else {
            Platform::Unsupported
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckState {
    Ok,
    Warn,
    Bad,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChecklistItem {
    pub label: String,
    pub state: CheckState,
    /// A value worth a glance. Shown in every state.
    pub detail: Option<String>,
    /// What to do about it. Shown only when `state` is not `Ok`.
    pub hint: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChecklistSection {
    pub title: String,
    pub items: Vec<ChecklistItem>,
}

#[derive(Debug, Clone)]
pub struct TelegramPersona {
    pub persona: String,
    pub stated: bool,
    pub listeners: usize,
    pub healthy: bool,
    pub detail: String,
}

#[derive(Debug, Clone)]
pub struct TelegramReport {
    pub healthy: bool,
    pub listeners: usize,
    pub personas: Vec<TelegramPersona>,
}

#[derive(Debug, Clone)]
pub struct PhantomchatPersona {
    pub persona: String,
    pub stated: bool,
    pub relays: usize,
    pub allowed: usize,
    pub tofu: bool,
    pub listener: bool,
    pub healthy: bool,
    pub detail: String,
}

#[derive(Debug, Clone)]
pub struct PhantomchatReport {
    pub healthy: bool,
    pub listeners: usize,
    pub personas: Vec<PhantomchatPersona>,
}

#[derive(Debug, Clone)]
pub struct VaultPersona {
    pub persona: String,
    pub present: bool,
    pub identity: bool,
    pub secrets: usize,
    pub undecryptable: Vec<String>,
    pub healthy: bool,
    pub detail: String,
}

#[derive(Debug, Clone)]
pub struct VaultReport {
    pub healthy: bool,
    pub personas: Vec<VaultPersona>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NightlyHealth {
    Ok,
    Running,
    Warning,
    Error,
}

#[derive(Debug, Clone)]
pub struct NightlyReport {
    pub last_run: Option<String>,
    pub last_status: Option<String>,
    pub errors: Option<Vec<String>>,
    pub age_hours: Option<f64>,
    pub health: NightlyHealth,
    pub detail: String,
    pub backlog: usize,
    pub oldest_pending: Option<String>,
}

#[derive(Debug, Clone)]
pub struct MemoryDbReport {
    pub path: String,
    pub healthy: bool,
    pub detail: String,
    pub bytes: u64,
    /// Verified snapshots available, newest first (count).
    pub restore_points: usize,
    pub newest_good: Option<String>,
    pub unretired_drawers: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct ServiceLogsReport {
    pub dir: String,
    pub bytes: u64,
    pub max_bytes: u64,
    pub keep: u32,
    pub over_cap: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct CaptureReport {
    pub window_hours: u32,
    pub user_turns: usize,
    pub captures: usize,
    pub dry_day: bool,
}

#[derive(Debug, Clone)]
pub struct TimerState {
    pub last_fired: Option<String>,
    pub age_minutes: Option<u32>,
    pub stale: bool,
    pub threshold_minutes: u32,
}

#[derive(Debug, Clone)]
pub struct TimersReport {
    pub heartbeat: TimerState,
    pub tick: TimerState,
}

#[derive(Debug, Clone)]
pub struct SystemdReport {
    pub missing_unit_files: Vec<String>,
    pub drifted_unit_files: Vec<String>,
    pub inactive_timers: Vec<String>,
    pub repaired: bool,
}

#[derive(Debug, Clone)]
pub struct MaintenanceEntry {
    pub persona: String,
    pub last_heartbeat: Option<String>,
    pub heartbeat_age_minutes: Option<u32>,
    pub heartbeat_stale: bool,
    pub nightly_backlog: usize,
}

#[derive(Debug, Clone)]
pub struct DefaultPersonaReport {
    pub resolved: String,
    pub provenance: String,
    pub exists: bool,
    pub served: bool,
    pub defect: Option<String>,
    pub mcp_servers: usize,
    pub mcp_error: Option<String>,
    pub mcp_elsewhere: Vec<String>,
    pub healthy: bool,
    pub detail: String,
}

#[derive(Debug, Clone)]
pub struct HarnessCheck {
    pub id: String,
    pub bin: String,
    pub resolved: Option<String>,
}

#[derive(Debug, Clone)]
pub struct HarnessesReport {
    pub path: String,
    pub checks: Vec<HarnessCheck>,
}

#[derive(Debug, Clone)]
pub struct PiExtensionReport {
    pub should_exist: bool,
    pub present: bool,
    pub drifted: bool,
    pub dir: String,
    pub repaired: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EditorAction {
    NotDetected,
    Current,
    Registered,
    Updated,
    Stale,
    Error,
}

impl EditorAction {
    fn as_str(self) -> &'static str {
        match self {
            EditorAction::NotDetected => "not-detected",
            EditorAction::Current => "current",
            EditorAction::Registered => "registered",
            EditorAction::Updated => "updated",
            EditorAction::Stale => "stale",
            EditorAction::Error => "error",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProposedApiStatus {
    Current,
    Enabled,
    Stale,
    Error,
}

#[derive(Debug, Clone)]
pub struct EditorConnectorResult {
    pub editor: String,
    pub action: EditorAction,
    pub settings_path: String,
    pub error: Option<String>,
    pub proposed_api: Option<ProposedApiStatus>,
    pub proposed_api_error: Option<String>,
}

/// `editorConnectorBroken` in `src/connectors/acp/autoInstall.ts`.
pub fn editor_connector_broken(r: &EditorConnectorResult) -> bool {
    matches!(r.action, EditorAction::Error | EditorAction::Stale)
        || matches!(
            r.proposed_api,
            Some(ProposedApiStatus::Error | ProposedApiStatus::Stale)
        )
}

#[derive(Debug, Clone)]
pub struct EmbeddingsReport {
    pub provider: String,
    pub semantic_search: bool,
}

#[derive(Debug, Clone)]
pub struct UpdateReport {
    pub channel: String,
    pub version: String,
}

/// The fields of `DoctorReport` (`src/cli/doctor.ts`) the checklist and the
/// screen read.
#[derive(Debug, Clone)]
pub struct DoctorReport {
    pub persona: String,
    pub telegram: TelegramReport,
    pub phantomchat: PhantomchatReport,
    pub vault: VaultReport,
    pub nightly: NightlyReport,
    pub memory_db: MemoryDbReport,
    pub service_logs: Option<ServiceLogsReport>,
    pub capture: CaptureReport,
    pub embeddings: EmbeddingsReport,
    pub update: UpdateReport,
    pub systemd: Option<SystemdReport>,
    pub timers: Option<TimersReport>,
    pub maintenance: Option<Vec<MaintenanceEntry>>,
    pub default_persona: DefaultPersonaReport,
    pub harnesses: Option<HarnessesReport>,
    pub pi_extension: Option<PiExtensionReport>,
    pub editor_connectors: Option<Vec<EditorConnectorResult>>,
}

/// `3` -> `3 personas`, `1` -> `1 persona`.
fn plural(n: usize, one: &str) -> String {
    format!(
        "{n} {}",
        if n == 1 {
            one.to_string()
        } else {
            format!("{one}s")
        }
    )
}

fn plural_many(n: usize, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

/// `heartbeatStatusCommand` in `src/lib/platform.ts`.
fn heartbeat_status_command(persona: &str, platform: Platform) -> String {
    match platform {
        Platform::Darwin => {
            format!("launchctl print gui/$(id -u)/dev.phantombot.heartbeat.{persona}")
        }
        Platform::Windows => {
            format!("schtasks /Query /TN \"\\Phantombot\\heartbeat-{persona}\" /V /FO LIST")
        }
        Platform::Linux | Platform::Unsupported => {
            format!("systemctl --user status phantombot-heartbeat@{persona}.timer")
        }
    }
}

fn core_items(r: &DoctorReport, platform: Platform) -> Vec<ChecklistItem> {
    let mut items: Vec<ChecklistItem> = Vec::new();

    // Memory database.
    let mem = &r.memory_db;
    let mem_hint = if mem.healthy {
        None
    } else {
        Some(match &mem.newest_good {
            Some(good) => format!(
                "{} — newest good snapshot {good}; restore with `phantombot memory backup`",
                mem.detail
            ),
            None => format!("{} — no verified snapshot to restore from", mem.detail),
        })
    };
    items.push(ChecklistItem {
        label: "memory database".to_string(),
        state: if mem.healthy {
            CheckState::Ok
        } else {
            CheckState::Bad
        },
        detail: Some(format!(
            "{} · {}",
            human_bytes(Some(mem.bytes)),
            plural(mem.restore_points, "restore point")
        )),
        hint: mem_hint,
    });

    if !mem.unretired_drawers.is_empty() {
        items.push(ChecklistItem {
            label: "drawer files".to_string(),
            state: CheckState::Warn,
            detail: Some(format!(
                "{} still on disk",
                plural(mem.unretired_drawers.len(), "file")
            )),
            hint: Some(format!(
                "retirement held back {} — nothing reads them",
                mem.unretired_drawers.join(", ")
            )),
        });
    }

    // Secrets vault.
    {
        let broken: Vec<&VaultPersona> = r.vault.personas.iter().filter(|p| !p.healthy).collect();
        let with_vault = r.vault.personas.iter().filter(|p| p.present).count();
        let secrets: usize = r.vault.personas.iter().map(|p| p.secrets).sum();
        let detail = if with_vault == 0 {
            "no vault yet".to_string()
        } else {
            format!(
                "{} across {}",
                plural(secrets, "secret"),
                plural(with_vault, "persona")
            )
        };
        let hint = if broken.is_empty() {
            None
        } else {
            Some(
                broken
                    .iter()
                    .map(|p| format!("{}: {}", p.persona, p.detail))
                    .collect::<Vec<_>>()
                    .join("; "),
            )
        };
        items.push(ChecklistItem {
            label: "secrets vault".to_string(),
            state: if broken.is_empty() {
                CheckState::Ok
            } else {
                CheckState::Bad
            },
            detail: Some(detail),
            hint,
        });
    }

    // Nightly sweep.
    let nightly = &r.nightly;
    let nightly_state = match nightly.health {
        NightlyHealth::Ok => CheckState::Ok,
        NightlyHealth::Error => CheckState::Bad,
        NightlyHealth::Running | NightlyHealth::Warning => CheckState::Warn,
    };
    let nightly_hint = if nightly.health == NightlyHealth::Ok {
        None
    } else {
        let joined = nightly
            .errors
            .as_ref()
            .filter(|e| !e.is_empty())
            .map(|e| e.join("; "));
        Some(joined.unwrap_or_else(|| {
            "the sweep distils the day into the drawers and kb/ — a backlog means none of that happened"
                .to_string()
        }))
    };
    items.push(ChecklistItem {
        label: "nightly sweep".to_string(),
        state: nightly_state,
        detail: Some(nightly.detail.clone()),
        hint: nightly_hint,
    });

    if nightly.backlog > 0 {
        let oldest = nightly
            .oldest_pending
            .as_ref()
            .map(|o| format!(", oldest {o}"))
            .unwrap_or_default();
        items.push(ChecklistItem {
            label: "nightly backlog".to_string(),
            state: CheckState::Warn,
            detail: Some(format!("{} pending{oldest}", plural(nightly.backlog, "day"))),
            hint: Some(
                "the next sweep catches up on its own; it only needs chasing if this number keeps growing"
                    .to_string(),
            ),
        });
    }

    // Capture.
    let capture = &r.capture;
    items.push(ChecklistItem {
        label: "capture".to_string(),
        state: if capture.dry_day {
            CheckState::Warn
        } else {
            CheckState::Ok
        },
        detail: Some(format!(
            "{} from {} in {}h",
            capture.captures,
            plural(capture.user_turns, "turn"),
            capture.window_hours
        )),
        hint: if capture.dry_day {
            Some(
                "turns but no captures — nothing from today will reach the drawers or MEMORY.md"
                    .to_string(),
            )
        } else {
            None
        },
    });

    if let Some(timers) = &r.timers {
        for (label, t) in [
            ("heartbeat timer", &timers.heartbeat),
            ("tick timer", &timers.tick),
        ] {
            let detail = match &t.last_fired {
                None => "never fired".to_string(),
                Some(_) => format!("fired {}m ago", t.age_minutes.unwrap_or_default()),
            };
            let hint = if t.stale {
                Some(if platform == Platform::Linux {
                    format!(
                        "no marker newer than {}m — doctor re-arms it; systemd can report a timer active while it has stopped firing",
                        t.threshold_minutes
                    )
                } else {
                    format!(
                        "no marker newer than {}m — doctor only re-arms systemd timers; check the scheduler job (a sleeping machine also delays it)",
                        t.threshold_minutes
                    )
                })
            } else {
                None
            };
            items.push(ChecklistItem {
                label: label.to_string(),
                state: if t.stale {
                    CheckState::Warn
                } else {
                    CheckState::Ok
                },
                detail: Some(detail),
                hint,
            });
        }
    }

    if let Some(systemd) = &r.systemd {
        let broken: Vec<&String> = systemd
            .missing_unit_files
            .iter()
            .chain(&systemd.drifted_unit_files)
            .chain(&systemd.inactive_timers)
            .collect();
        let names: Vec<String> = broken.iter().map(|s| (*s).clone()).collect();
        let detail = if broken.is_empty() {
            "all present and armed".to_string()
        } else if systemd.repaired {
            format!("repaired {}", plural(broken.len(), "unit"))
        } else {
            format!("{} broken", plural(broken.len(), "unit"))
        };
        let hint = if broken.is_empty() {
            None
        } else if systemd.repaired {
            Some(format!("re-rendered / re-armed: {}", names.join(", ")))
        } else {
            Some(format!(
                "{} — run `phantombot doctor` without --no-repair",
                names.join(", ")
            ))
        };
        let state = if broken.is_empty() {
            CheckState::Ok
        } else if systemd.repaired {
            CheckState::Warn
        } else {
            CheckState::Bad
        };
        items.push(ChecklistItem {
            label: "systemd units".to_string(),
            state,
            detail: Some(detail),
            hint,
        });
    }

    if let Some(maintenance) = &r.maintenance {
        let behind: Vec<&MaintenanceEntry> = maintenance
            .iter()
            .filter(|m| m.heartbeat_stale || m.nightly_backlog > 0)
            .collect();
        if behind.is_empty() {
            items.push(ChecklistItem {
                label: "persona maintenance".to_string(),
                state: CheckState::Ok,
                detail: Some(format!("{} current", plural(maintenance.len(), "persona"))),
                hint: None,
            });
        } else {
            for m in behind {
                let detail = if m.heartbeat_stale {
                    match (&m.last_heartbeat, m.heartbeat_age_minutes) {
                        (None, _) => "heartbeat never fired".to_string(),
                        (Some(_), age) => format!("heartbeat {}m ago", age.unwrap_or_default()),
                    }
                } else {
                    format!("nightly {} pending", plural(m.nightly_backlog, "date"))
                };
                items.push(ChecklistItem {
                    label: format!("maintenance: {}", m.persona),
                    state: CheckState::Warn,
                    detail: Some(detail),
                    hint: Some(format!(
                        "check `{}`",
                        heartbeat_status_command(&m.persona, platform)
                    )),
                });
            }
        }
    }

    let dp = &r.default_persona;
    let dp_hint = if dp.healthy {
        None
    } else {
        Some(dp.defect.clone().unwrap_or_else(|| {
            if dp.served {
                dp.detail.clone()
            } else {
                format!(
                    "{} is the default but is not served — the config contradicts itself",
                    dp.resolved
                )
            }
        }))
    };
    items.push(ChecklistItem {
        label: "default persona".to_string(),
        state: if dp.healthy {
            CheckState::Ok
        } else {
            CheckState::Bad
        },
        detail: Some(format!("{} (from {})", dp.resolved, dp.provenance)),
        hint: dp_hint,
    });

    if let Some(logs) = &r.service_logs {
        items.push(ChecklistItem {
            label: "service logs".to_string(),
            state: if logs.over_cap.is_empty() {
                CheckState::Ok
            } else {
                CheckState::Warn
            },
            detail: Some(format!(
                "{} · cap {} × {}",
                human_bytes(Some(logs.bytes)),
                human_bytes(Some(logs.max_bytes)),
                logs.keep
            )),
            hint: if logs.over_cap.is_empty() {
                None
            } else {
                Some(format!(
                    "over cap, rotated on the next heartbeat: {}",
                    logs.over_cap.join(", ")
                ))
            },
        });
    }

    items.push(ChecklistItem {
        label: "release ring".to_string(),
        state: CheckState::Ok,
        detail: Some(format!("{} · v{}", r.update.channel, r.update.version)),
        hint: None,
    });

    items
}

fn channel_items(r: &DoctorReport) -> Vec<ChecklistItem> {
    let mut items: Vec<ChecklistItem> = Vec::new();

    let tg = &r.telegram;
    let stated = tg.personas.iter().filter(|p| p.stated).count();
    let tg_detail = if stated == 0 {
        "not configured".to_string()
    } else {
        format!(
            "{} across {}",
            plural(tg.listeners, "listener"),
            plural(stated, "persona")
        )
    };
    let tg_hint = if tg.healthy {
        None
    } else {
        Some(
            tg.personas
                .iter()
                .filter(|p| !p.healthy)
                .map(|p| format!("{}: {}", p.persona, p.detail))
                .collect::<Vec<_>>()
                .join("; "),
        )
    };
    items.push(ChecklistItem {
        label: "telegram".to_string(),
        state: if tg.healthy {
            CheckState::Ok
        } else {
            CheckState::Bad
        },
        detail: Some(tg_detail),
        hint: tg_hint,
    });

    let pc = &r.phantomchat;
    let pc_detail = if pc.personas.is_empty() {
        "not configured".to_string()
    } else {
        format!(
            "{} across {}",
            plural(pc.listeners, "listener"),
            plural(pc.personas.len(), "persona")
        )
    };
    let pc_hint = if pc.healthy {
        None
    } else {
        Some(
            pc.personas
                .iter()
                .filter(|p| !p.healthy)
                .map(|p| format!("{}: {}", p.persona, p.detail))
                .collect::<Vec<_>>()
                .join("; "),
        )
    };
    items.push(ChecklistItem {
        label: "phantomchat".to_string(),
        state: if pc.healthy {
            CheckState::Ok
        } else {
            CheckState::Bad
        },
        detail: Some(pc_detail),
        hint: pc_hint,
    });

    let emb = &r.embeddings;
    let emb_detail = if emb.semantic_search {
        format!("{} · semantic search on", emb.provider)
    } else if emb.provider == "none" {
        "no provider · keyword search only".to_string()
    } else {
        format!("{} configured but incomplete", emb.provider)
    };
    let emb_hint = if emb.semantic_search {
        None
    } else if emb.provider == "none" {
        Some("optional — memory search works on keyword matching without it".to_string())
    } else {
        Some(
            "the provider is set but unusable (commonly a revoked or missing API key) — search has silently dropped to keyword-only"
                .to_string(),
        )
    };
    items.push(ChecklistItem {
        label: "embeddings".to_string(),
        state: if emb.semantic_search {
            CheckState::Ok
        } else {
            CheckState::Warn
        },
        detail: Some(emb_detail),
        hint: emb_hint,
    });

    items
}

fn integration_items(r: &DoctorReport) -> Vec<ChecklistItem> {
    let mut items: Vec<ChecklistItem> = Vec::new();

    if let Some(harnesses) = &r.harnesses {
        let missing: Vec<&HarnessCheck> = harnesses
            .checks
            .iter()
            .filter(|h| h.resolved.is_none())
            .collect();
        let detail = if missing.is_empty() {
            let ids: Vec<&str> = harnesses.checks.iter().map(|h| h.id.as_str()).collect();
            if ids.is_empty() {
                "none configured".to_string()
            } else {
                ids.join(", ")
            }
        } else {
            format!(
                "{} not found",
                plural_many(missing.len(), "harness", "harnesses")
            )
        };
        let hint = if missing.is_empty() {
            None
        } else {
            Some(format!(
                "{} not on the service PATH",
                missing
                    .iter()
                    .map(|h| format!("{}: '{}'", h.id, h.bin))
                    .collect::<Vec<_>>()
                    .join("; ")
            ))
        };
        items.push(ChecklistItem {
            label: "harness binaries".to_string(),
            state: if missing.is_empty() {
                CheckState::Ok
            } else {
                CheckState::Bad
            },
            detail: Some(detail),
            hint,
        });
    }

    let dp = &r.default_persona;
    let mcp_state = if dp.mcp_error.is_some() {
        CheckState::Bad
    } else if dp.mcp_servers == 0 && !dp.mcp_elsewhere.is_empty() {
        CheckState::Warn
    } else {
        CheckState::Ok
    };
    let mcp_detail = if dp.mcp_error.is_some() {
        "registry does not load".to_string()
    } else {
        format!("{} for {}", plural(dp.mcp_servers, "server"), dp.resolved)
    };
    let mcp_hint = if let Some(error) = &dp.mcp_error {
        Some(error.clone())
    } else if dp.mcp_servers == 0 && !dp.mcp_elsewhere.is_empty() {
        Some(format!(
            "{} has none while {} does — check the default persona is the one you meant",
            dp.resolved,
            dp.mcp_elsewhere.join(", ")
        ))
    } else {
        None
    };
    items.push(ChecklistItem {
        label: "mcp servers".to_string(),
        state: mcp_state,
        detail: Some(mcp_detail),
        hint: mcp_hint,
    });

    if let Some(p) = &r.pi_extension {
        let ok = if p.should_exist {
            p.present && (!p.drifted || p.repaired)
        } else {
            !p.present || p.repaired
        };
        let detail = if !p.should_exist {
            if p.present {
                "present but not wanted".to_string()
            } else {
                "correctly absent".to_string()
            }
        } else if p.repaired {
            if p.present {
                "re-stamped".to_string()
            } else {
                "stamped".to_string()
            }
        } else if p.drifted {
            "drifted".to_string()
        } else {
            "present and current".to_string()
        };
        let hint = if ok {
            None
        } else {
            Some(format!(
                "{} — run `phantombot doctor` to {}",
                p.dir,
                if p.should_exist { "re-stamp" } else { "remove" }
            ))
        };
        items.push(ChecklistItem {
            label: "pi extension".to_string(),
            state: if ok { CheckState::Ok } else { CheckState::Bad },
            detail: Some(detail),
            hint,
        });
    }

    for e in r.editor_connectors.iter().flatten() {
        let registration_broken = matches!(e.action, EditorAction::Error | EditorAction::Stale);
        let proposed_broken = matches!(
            e.proposed_api,
            Some(ProposedApiStatus::Stale | ProposedApiStatus::Error)
        );
        let detail = match e.action {
            EditorAction::NotDetected => "not installed on this machine".to_string(),
            EditorAction::Current => "registered and current".to_string(),
            other => other.as_str().to_string(),
        };
        let hint = if registration_broken {
            Some(match &e.error {
                Some(error) => format!("{} — {error}", e.settings_path),
                None => format!(
                    "{} — run `phantombot doctor` without --no-repair",
                    e.settings_path
                ),
            })
        } else if proposed_broken {
            Some(match e.proposed_api {
                Some(ProposedApiStatus::Stale) => "not allow-listed in ~/.vscode/argv.json — falls back to the `@phantombot` participant instead of a native chat session; run `phantombot doctor` without --no-repair".to_string(),
                _ => format!(
                    "proposed-api could not be allow-listed{}",
                    e.proposed_api_error
                        .as_ref()
                        .map(|err| format!(" — {err}"))
                        .unwrap_or_default()
                ),
            })
        } else {
            None
        };
        items.push(ChecklistItem {
            label: format!("acp: {}", e.editor),
            state: if editor_connector_broken(e) {
                CheckState::Bad
            } else {
                CheckState::Ok
            },
            detail: Some(detail),
            hint,
        });
    }

    items
}

/// The whole checklist, in display order (`doctorChecklist` in
/// `src/tui/doctorChecklist.ts`). Empty sections are dropped.
pub fn doctor_checklist(r: &DoctorReport, platform: Platform) -> Vec<ChecklistSection> {
    [
        ChecklistSection {
            title: "CORE".to_string(),
            items: core_items(r, platform),
        },
        ChecklistSection {
            title: "CHANNELS".to_string(),
            items: channel_items(r),
        },
        ChecklistSection {
            title: "INTEGRATIONS".to_string(),
            items: integration_items(r),
        },
    ]
    .into_iter()
    .filter(|s| !s.items.is_empty())
    .collect()
}

/// The worst state anywhere in the checklist — the screen's headline verdict.
pub fn checklist_verdict(sections: &[ChecklistSection]) -> CheckState {
    let mut verdict = CheckState::Ok;
    for item in sections.iter().flat_map(|s| s.items.iter()) {
        match item.state {
            CheckState::Bad => return CheckState::Bad,
            CheckState::Warn => verdict = CheckState::Warn,
            CheckState::Ok => {}
        }
    }
    verdict
}

/// Everything the Doctor screen renders besides its geometry.
pub struct DoctorView<'a> {
    pub report: Option<&'a DoctorReport>,
    /// The `/status` reading — live subsystem probes, gathered alongside.
    pub status: &'a [(String, String)],
    pub running: bool,
    pub version: &'a str,
    pub platform: Platform,
}

enum Row<'a> {
    Heading(&'a str),
    Check(&'a ChecklistItem),
    Hint(&'a ChecklistItem),
    Status(&'a str, &'a str),
}

const FOOTER: [FooterKey; 3] = [
    FooterKey {
        icon: Some(BADGE_SCROLL),
        key: "↑↓",
        label: "Scroll",
    },
    FooterKey {
        icon: Some(BADGE_RUN),
        key: "a",
        label: "Run again",
    },
    FooterKey {
        icon: Some(BADGE_BACK),
        key: "esc",
        label: "Back",
    },
];

fn mark_of(state: CheckState) -> &'static str {
    match state {
        CheckState::Ok => GLYPH_OK,
        CheckState::Warn => GLYPH_WARN,
        CheckState::Bad => GLYPH_BAD,
    }
}

/// The colour of a check's mark and hint (`colourOf` in `Doctor.tsx`).
fn colour_of(state: CheckState) -> Style {
    match state {
        CheckState::Ok => ok_style(),
        CheckState::Warn => warn_style(),
        CheckState::Bad => bad_style(),
    }
}

/// Render the Doctor screen into a fresh `cols` x `rows` canvas.
pub fn render_doctor(view: &DoctorView, cols: usize, rows: usize, offset: usize) -> Canvas {
    let mut canvas = Canvas::new(cols, rows);
    let sections = view
        .report
        .map(|r| doctor_checklist(r, view.platform))
        .unwrap_or_default();
    let verdict = checklist_verdict(&sections);
    let status_line = if view.running {
        Some("running...".to_string())
    } else if view.report.is_none() {
        None
    } else {
        Some(match verdict {
            CheckState::Ok => format!("{GLYPH_UP} healthy"),
            CheckState::Warn => format!("{GLYPH_WARN} check the yellow lines"),
            CheckState::Bad => format!("{GLYPH_BAD} needs attention"),
        })
    };
    let spec = FrameSpec {
        title: &["phantombot", "doctor"],
        status: status_line,
        status_color: None,
        footer: &FOOTER,
    };
    let body = draw_frame(&mut canvas, rows, &spec, view.version);
    let left = body.left;
    let width = body.width;
    let mut y = body.top;

    let Some(r) = view.report else {
        let msg = if view.running {
            "running checks..."
        } else {
            "no report yet — press a"
        };
        canvas.put_styled(left, y, msg, dim_style());
        return canvas;
    };

    // The persona heading is dim AND bold (`color={theme.dim} bold`).
    canvas.put_styled(left, y, &r.persona.to_uppercase(), dim_style().bold());
    y += 1;
    rule(&mut canvas, &body, y);
    y += 1;

    let mut list: Vec<Row> = Vec::new();
    for section in &sections {
        list.push(Row::Heading(&section.title));
        for item in &section.items {
            list.push(Row::Check(item));
            if item.hint.is_some() {
                list.push(Row::Hint(item));
            }
        }
    }
    if !view.status.is_empty() {
        list.push(Row::Heading("STATUS"));
        for (label, value) in view.status {
            list.push(Row::Status(label, value));
        }
    }

    // Chrome: the two "more" markers (2) and the rule under the header (1), on
    // top of what the frame itself consumes. Every row is exactly one terminal
    // line, so the window is a slice and the offset is clamped here.
    let viewport = rows
        .saturating_sub(1)
        .saturating_sub(3 + FRAME_CHROME_ROWS)
        .max(1);
    let budget = viewport.max(3);
    let start = offset.min(list.len().saturating_sub(budget));
    let end = list.len().min(start + budget);
    let above = start;
    let below = list.len().saturating_sub(start + budget);

    let above_text = if above > 0 {
        format!("▲ {above} more above")
    } else {
        " ".to_string()
    };
    canvas.put_styled(left, y, &above_text, dim_style());
    y += 1;

    let detail_x = left + 2 + LABEL_COLS;
    let detail_w = width.saturating_sub(2 + LABEL_COLS);
    for row in &list[start..end] {
        match row {
            // Section headings are accent AND bold (`color={theme.accent} bold`).
            Row::Heading(text) => canvas.put_styled(left, y, text, accent_style().bold()),
            Row::Check(item) => {
                // The mark carries the check's colour; label is plain, the
                // detail `theme.dim` (`Check` in Doctor.tsx).
                canvas.put_styled(left, y, mark_of(item.state), colour_of(item.state));
                canvas.put(left + 2, y, &truncate(&item.label, LABEL_COLS));
                canvas.put_styled(
                    detail_x,
                    y,
                    &truncate(item.detail.as_deref().unwrap_or(""), detail_w),
                    dim_style(),
                );
            }
            Row::Hint(item) => {
                // The hint is coloured like its check, not dim.
                let text = format!("→ {}", item.hint.as_deref().unwrap_or(""));
                canvas.put_styled(
                    left + 2,
                    y,
                    &truncate(&text, width.saturating_sub(2)),
                    colour_of(item.state),
                );
            }
            Row::Status(label, value) => {
                // The status label is `theme.dim`, its value plain.
                canvas.put_styled(left + 2, y, &truncate(label, LABEL_COLS), dim_style());
                canvas.put(detail_x, y, &truncate(value, detail_w));
            }
        }
        y += 1;
    }

    let below_text = if below > 0 {
        format!("▼ {below} more below")
    } else {
        " ".to_string()
    };
    canvas.put_styled(
        left,
        body.bottom.saturating_sub(1),
        &below_text,
        dim_style(),
    );

    canvas
}

/// The scroll offset `Doctor.tsx` keeps (`useState(0)`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DoctorState {
    pub offset: usize,
}

/// The key class this screen's `useInput` reads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DoctorKey {
    Escape,
    LeftArrow,
    UpArrow,
    DownArrow,
    /// A printable chunk (Ink's `char` argument).
    Char(String),
    Other,
}

/// What a keypress asks the caller to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DoctorAction {
    Back,
    Rerun,
}

/// Apply one keypress exactly as `Doctor.tsx`'s `useInput` does.
pub fn apply_key(state: &mut DoctorState, key: DoctorKey) -> Option<DoctorAction> {
    match key {
        DoctorKey::Escape | DoctorKey::LeftArrow => Some(DoctorAction::Back),
        DoctorKey::Char(text) if text == "a" => Some(DoctorAction::Rerun),
        DoctorKey::DownArrow => {
            state.offset += 1;
            None
        }
        DoctorKey::UpArrow => {
            state.offset = state.offset.saturating_sub(1);
            None
        }
        DoctorKey::Char(_) | DoctorKey::Other => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn golden(name: &str) -> Vec<String> {
        let path: PathBuf = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../app/tui-frames")
            .join(format!("{name}.txt"));
        let text = std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
        text.split('\n').map(|s| s.to_string()).collect()
    }

    const VERSION: &str = "0.1.0-dev";

    fn fixture_status() -> Vec<(String, String)> {
        vec![
            ("phantom".to_string(), format!("alice · v{VERSION}")),
            ("channel".to_string(), "stable".to_string()),
            ("chain".to_string(), "claude".to_string()),
            ("models".to_string(), "claude: opus".to_string()),
            (
                "memory".to_string(),
                "okf active (local keyword + link-graph)".to_string(),
            ),
            ("voice".to_string(), "none".to_string()),
            ("dreaming".to_string(), "OK (nothing pending)".to_string()),
        ]
    }

    fn fixture_report() -> DoctorReport {
        let vault_persona = |name: &str| VaultPersona {
            persona: name.to_string(),
            present: false,
            identity: true,
            secrets: 0,
            undecryptable: Vec::new(),
            healthy: true,
            detail: String::new(),
        };
        DoctorReport {
            persona: "alice".to_string(),
            telegram: TelegramReport {
                healthy: true,
                listeners: 0,
                personas: Vec::new(),
            },
            phantomchat: PhantomchatReport {
                healthy: true,
                listeners: 0,
                personas: Vec::new(),
            },
            vault: VaultReport {
                healthy: true,
                personas: vec![vault_persona("alice"), vault_persona("bob")],
            },
            nightly: NightlyReport {
                last_run: None,
                last_status: None,
                errors: None,
                age_hours: None,
                health: NightlyHealth::Ok,
                detail: "nothing pending".to_string(),
                backlog: 0,
                oldest_pending: None,
            },
            memory_db: MemoryDbReport {
                path: "/tmp/pb-tui-AAAAAA/data/phantombot/memory/memory.sqlite".to_string(),
                healthy: true,
                detail: "ok".to_string(),
                bytes: 212_992,
                restore_points: 0,
                newest_good: None,
                unretired_drawers: Vec::new(),
            },
            service_logs: None,
            capture: CaptureReport {
                window_hours: 24,
                user_turns: 0,
                captures: 0,
                dry_day: false,
            },
            embeddings: EmbeddingsReport {
                provider: "none".to_string(),
                semantic_search: false,
            },
            update: UpdateReport {
                channel: "stable".to_string(),
                version: VERSION.to_string(),
            },
            systemd: None,
            timers: None,
            maintenance: None,
            default_persona: DefaultPersonaReport {
                resolved: "alice".to_string(),
                provenance: "config".to_string(),
                exists: true,
                served: true,
                defect: None,
                mcp_servers: 0,
                mcp_error: None,
                mcp_elsewhere: Vec::new(),
                healthy: true,
                detail: "ok".to_string(),
            },
            harnesses: None,
            pi_extension: None,
            editor_connectors: None,
        }
    }

    #[test]
    fn doctor_frame_matches_the_ink_golden() {
        let report = fixture_report();
        let status = fixture_status();
        let view = DoctorView {
            report: Some(&report),
            status: &status,
            running: false,
            version: VERSION,
            platform: Platform::Linux,
        };
        let canvas = render_doctor(&view, 100, 40, 0);
        let want: Vec<String> = golden("doctor")
            .into_iter()
            .map(|l| l.replace("<VERSION>", VERSION))
            .collect();
        for y in 0..40 {
            assert_eq!(
                canvas.line(y),
                want.get(y).cloned().unwrap_or_default(),
                "row {y} differs from the recorded frame"
            );
        }
    }

    #[test]
    fn the_ansi_frame_styles_the_doctor_checklist() {
        let report = fixture_report();
        let status = fixture_status();
        let view = DoctorView {
            report: Some(&report),
            status: &status,
            running: false,
            version: VERSION,
            platform: Platform::Linux,
        };
        let canvas = render_doctor(&view, 100, 40, 0);

        // The persona heading is dim AND bold (`color={theme.dim} bold`).
        assert!(canvas.ansi_line(2).contains("\x1b[0;1;90mALICE"));

        // Section headings are accent AND bold.
        assert!(canvas.ansi_line(5).contains("\x1b[0;1;36mCORE"));
        assert!(canvas.ansi_line(19).contains("\x1b[0;1;36mSTATUS"));

        // An ok check: green mark, plain label, dim detail.
        let ok_row = canvas.ansi_line(6);
        assert!(ok_row.contains("\x1b[0;32m✓"));
        assert!(ok_row.contains("\x1b[0;90m208 KB"));

        // A warn check: yellow mark, dim detail, and a hint coloured like its
        // check (not dim).
        assert!(canvas.ansi_line(15).contains("\x1b[0;33m⚠"));
        let hint = canvas.ansi_line(16);
        assert!(hint.contains("\x1b[0;33m→ optional"));

        // Status rows: dim label, plain value.
        let status_row = canvas.ansi_line(20);
        assert!(status_row.contains("\x1b[0;90mphantom"));
        assert!(status_row.contains("alice · v"));

        // A bad check keeps the red mark and red hint.
        let mut bad_report = fixture_report();
        bad_report.memory_db.healthy = false;
        bad_report.memory_db.detail = "integrity check failed".to_string();
        let bad_view = DoctorView {
            report: Some(&bad_report),
            status: &[],
            running: false,
            version: VERSION,
            platform: Platform::Linux,
        };
        let bad_canvas = render_doctor(&bad_view, 100, 40, 0);
        let bad_y = (0..40)
            .find(|&y| bad_canvas.line(y).contains("✗ memory database"))
            .expect("bad memory check is on screen");
        assert!(bad_canvas.ansi_line(bad_y).contains("\x1b[0;31m✗"));
        let bad_hint = bad_canvas.ansi_line(bad_y + 1);
        assert!(bad_hint.contains("\x1b[0;31m→ integrity check failed"));

        // The scroll markers are dim (a short window makes the list scroll).
        let scrolled = render_doctor(&view, 100, 12, 2);
        assert!(scrolled.ansi_line(4).contains("\x1b[0;90m▲ 2 more above"));
        let below = (0..12)
            .map(|y| scrolled.ansi_line(y))
            .find(|l| l.contains("more below"))
            .expect("below marker");
        assert!(below.contains("\x1b[0;90m▼"));

        // The empty/running message is dim.
        let empty = render_doctor(
            &DoctorView {
                report: None,
                status: &[],
                running: true,
                version: VERSION,
                platform: Platform::Linux,
            },
            100,
            40,
            0,
        );
        assert!(empty.ansi_line(2).contains("\x1b[0;90mrunning checks..."));
    }

    #[test]
    fn checklist_sections_and_verdict() {
        let report = fixture_report();
        let sections = doctor_checklist(&report, Platform::Linux);
        let titles: Vec<&str> = sections.iter().map(|s| s.title.as_str()).collect();
        assert_eq!(titles, vec!["CORE", "CHANNELS", "INTEGRATIONS"]);
        let core: Vec<&str> = sections[0].items.iter().map(|i| i.label.as_str()).collect();
        assert_eq!(
            core,
            vec![
                "memory database",
                "secrets vault",
                "nightly sweep",
                "capture",
                "default persona",
                "release ring"
            ]
        );
        // The golden box is warn-only (embeddings keyword-only).
        assert_eq!(checklist_verdict(&sections), CheckState::Warn);
        // A hint is only ever attached to a check that is not green.
        for item in sections.iter().flat_map(|s| s.items.iter()) {
            if item.hint.is_some() {
                assert_ne!(item.state, CheckState::Ok, "hint on green {}", item.label);
            }
        }
    }

    #[test]
    fn bad_beats_warn_in_the_verdict() {
        let make = |state, hint: Option<&str>| ChecklistSection {
            title: "CORE".to_string(),
            items: vec![ChecklistItem {
                label: "x".to_string(),
                state,
                detail: None,
                hint: hint.map(|h| h.to_string()),
            }],
        };
        assert_eq!(
            checklist_verdict(&[make(CheckState::Ok, None)]),
            CheckState::Ok
        );
        assert_eq!(
            checklist_verdict(&[
                make(CheckState::Warn, Some("h")),
                make(CheckState::Bad, Some("h"))
            ]),
            CheckState::Bad
        );
    }

    #[test]
    fn doctor_scroll_window_reports_rows_above_and_below() {
        let report = fixture_report();
        let status = fixture_status();
        let view = DoctorView {
            report: Some(&report),
            status: &status,
            running: false,
            version: VERSION,
            platform: Platform::Linux,
        };
        // 22 body rows; a 16-row window budgets 11 (16 - 1 - 4, min 3).
        let canvas = render_doctor(&view, 100, 16, 0);
        let lines: Vec<String> = (0..16).map(|y| canvas.line(y)).collect();
        assert!(
            lines.iter().any(|l| l.contains("▼ 11 more below")),
            "expected a below marker, got:\n{}",
            lines.join("\n")
        );
        // Scrolled to the end, the above marker counts the hidden rows.
        let canvas = render_doctor(&view, 100, 16, 999);
        let lines: Vec<String> = (0..16).map(|y| canvas.line(y)).collect();
        assert!(
            lines.iter().any(|l| l.contains("▲ 11 more above")),
            "expected an above marker, got:\n{}",
            lines.join("\n")
        );
    }

    #[test]
    fn unhealthy_items_carry_hints() {
        let mut report = fixture_report();
        report.memory_db.healthy = false;
        report.memory_db.detail = "integrity check failed".to_string();
        report.embeddings.provider = "gemini".to_string();
        let sections = doctor_checklist(&report, Platform::Linux);
        let items: Vec<&ChecklistItem> = sections.iter().flat_map(|s| s.items.iter()).collect();
        let mem = items.iter().find(|i| i.label == "memory database").unwrap();
        assert_eq!(mem.state, CheckState::Bad);
        assert_eq!(
            mem.hint.as_deref(),
            Some("integrity check failed — no verified snapshot to restore from")
        );
        let emb = items.iter().find(|i| i.label == "embeddings").unwrap();
        assert!(emb
            .hint
            .as_deref()
            .unwrap()
            .contains("provider is set but unusable"));
    }
    #[test]
    fn keys_match_the_doctor_use_input() {
        let mut state = DoctorState::default();
        assert_eq!(
            apply_key(&mut state, DoctorKey::Escape),
            Some(DoctorAction::Back)
        );
        assert_eq!(
            apply_key(&mut state, DoctorKey::LeftArrow),
            Some(DoctorAction::Back)
        );
        assert_eq!(
            apply_key(&mut state, DoctorKey::Char("a".to_string())),
            Some(DoctorAction::Rerun)
        );
        assert_eq!(apply_key(&mut state, DoctorKey::DownArrow), None);
        assert_eq!(state.offset, 1);
        assert_eq!(apply_key(&mut state, DoctorKey::DownArrow), None);
        assert_eq!(state.offset, 2);
        assert_eq!(apply_key(&mut state, DoctorKey::UpArrow), None);
        assert_eq!(state.offset, 1);
        assert_eq!(apply_key(&mut state, DoctorKey::UpArrow), None);
        assert_eq!(apply_key(&mut state, DoctorKey::UpArrow), None);
        assert_eq!(state.offset, 0);
        assert_eq!(
            apply_key(&mut state, DoctorKey::Char("A".to_string())),
            None
        );
        assert_eq!(apply_key(&mut state, DoctorKey::Other), None);
    }
}
