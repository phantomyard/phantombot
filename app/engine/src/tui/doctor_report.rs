//! The Doctor screen's report, read back from `doctor --json`
//! (`JSON.parse(buffer) as DoctorReport` in `src/tui/App.tsx`'s
//! `runTheDoctor`, R8b).
//!
//! The screen's report types (`tui::doctor::DoctorReport`) are the fields the
//! checklist and the screen read, ported from `doctorChecklist.ts`'s view of
//! `src/cli/doctor.ts`'s `DoctorReport` — a narrower, typed shape than the
//! document `phantombot doctor --json` prints. The app runs the same doctor
//! the CLI runs and parses its JSON (one reader of the box's health), so this
//! module is the bridge: it accepts the CLI's document and refuses one whose
//! shape does not match rather than silently painting an empty checklist.
//!
//! Every field the TUI report carries is REQUIRED in the document except the
//! ones the CLI omits when absent (`skip_serializing_if`), which map to
//! `None`. Unknown extra sections (`orphaned_tasks`, `decision_model`,
//! `harnessConfig`) are ignored — the checklist never read them.

use serde_json::{Map, Value};

use super::doctor::DoctorReport;
use super::doctor::{
    CaptureReport, DefaultPersonaReport, EditorAction, EditorConnectorResult, EmbeddingsReport,
    HarnessCheck, HarnessesReport, MaintenanceEntry, MemoryDbReport, NightlyHealth, NightlyReport,
    PhantomchatPersona, PhantomchatReport, PiExtensionReport, ProposedApiStatus, ServiceLogsReport,
    SystemdReport, TelegramPersona, TelegramReport, TimerState, TimersReport, UpdateReport,
    VaultPersona, VaultReport,
};

type Obj = Map<String, Value>;

/// `JSON.parse(buffer) as DoctorReport`: the TUI report from the document
/// `phantombot doctor --json` writes.
pub fn from_cli_json(json: &str) -> Result<DoctorReport, String> {
    let value: Value =
        serde_json::from_str(json).map_err(|e| format!("doctor report: invalid JSON: {e}"))?;
    from_value(&value)
}

/// The same read over an already-parsed document.
pub fn from_value(value: &Value) -> Result<DoctorReport, String> {
    let root = obj(value, "doctor")?;
    Ok(DoctorReport {
        persona: string(req(root, "persona", "doctor")?, "doctor.persona")?,
        telegram: telegram(req(root, "telegram", "doctor")?)?,
        phantomchat: phantomchat(req(root, "phantomchat", "doctor")?)?,
        vault: vault(req(root, "vault", "doctor")?)?,
        nightly: nightly(req(root, "nightly", "doctor")?)?,
        memory_db: memory_db(req(root, "memory_db", "doctor")?)?,
        service_logs: match root.get("service_logs") {
            None | Some(Value::Null) => None,
            Some(v) => Some(service_logs(v)?),
        },
        capture: capture(req(root, "capture", "doctor")?)?,
        embeddings: embeddings(req(root, "embeddings", "doctor")?)?,
        update: update(req(root, "update", "doctor")?)?,
        systemd: match root.get("systemd") {
            None | Some(Value::Null) => None,
            Some(v) => Some(systemd(v)?),
        },
        timers: match root.get("timers") {
            None | Some(Value::Null) => None,
            Some(v) => Some(timers(v)?),
        },
        maintenance: match root.get("maintenance") {
            None | Some(Value::Null) => None,
            Some(v) => Some(maintenance(v)?),
        },
        default_persona: default_persona(req(root, "default_persona", "doctor")?)?,
        harnesses: match root.get("harnesses") {
            None | Some(Value::Null) => None,
            Some(v) => Some(harnesses(v)?),
        },
        pi_extension: match root.get("piExtension") {
            None | Some(Value::Null) => None,
            Some(v) => Some(pi_extension(v)?),
        },
        editor_connectors: match root.get("editorConnectors") {
            None | Some(Value::Null) => None,
            Some(v) => Some(editor_connectors(v)?),
        },
    })
}

fn telegram(v: &Value) -> Result<TelegramReport, String> {
    let o = obj(v, "telegram")?;
    let mut personas = Vec::new();
    for (i, p) in list(req(o, "personas", "telegram")?, "telegram.personas")?
        .iter()
        .enumerate()
    {
        let path = format!("telegram.personas[{i}]");
        let p = obj(p, &path)?;
        personas.push(TelegramPersona {
            persona: string(req(p, "persona", &path)?, &format!("{path}.persona"))?,
            stated: boolean(req(p, "stated", &path)?, &format!("{path}.stated"))?,
            listeners: count(req(p, "listeners", &path)?, &format!("{path}.listeners"))?,
            healthy: boolean(req(p, "healthy", &path)?, &format!("{path}.healthy"))?,
            detail: string(req(p, "detail", &path)?, &format!("{path}.detail"))?,
        });
    }
    Ok(TelegramReport {
        healthy: boolean(req(o, "healthy", "telegram")?, "telegram.healthy")?,
        listeners: count(req(o, "listeners", "telegram")?, "telegram.listeners")?,
        personas,
    })
}

fn phantomchat(v: &Value) -> Result<PhantomchatReport, String> {
    let o = obj(v, "phantomchat")?;
    let mut personas = Vec::new();
    for (i, p) in list(req(o, "personas", "phantomchat")?, "phantomchat.personas")?
        .iter()
        .enumerate()
    {
        let path = format!("phantomchat.personas[{i}]");
        let p = obj(p, &path)?;
        personas.push(PhantomchatPersona {
            persona: string(req(p, "persona", &path)?, &format!("{path}.persona"))?,
            stated: boolean(req(p, "stated", &path)?, &format!("{path}.stated"))?,
            relays: count(req(p, "relays", &path)?, &format!("{path}.relays"))?,
            allowed: count(req(p, "allowed", &path)?, &format!("{path}.allowed"))?,
            tofu: boolean(req(p, "tofu", &path)?, &format!("{path}.tofu"))?,
            listener: boolean(req(p, "listener", &path)?, &format!("{path}.listener"))?,
            healthy: boolean(req(p, "healthy", &path)?, &format!("{path}.healthy"))?,
            detail: string(req(p, "detail", &path)?, &format!("{path}.detail"))?,
        });
    }
    Ok(PhantomchatReport {
        healthy: boolean(req(o, "healthy", "phantomchat")?, "phantomchat.healthy")?,
        listeners: count(req(o, "listeners", "phantomchat")?, "phantomchat.listeners")?,
        personas,
    })
}

fn vault(v: &Value) -> Result<VaultReport, String> {
    let o = obj(v, "vault")?;
    let mut personas = Vec::new();
    for (i, p) in list(req(o, "personas", "vault")?, "vault.personas")?
        .iter()
        .enumerate()
    {
        let path = format!("vault.personas[{i}]");
        let p = obj(p, &path)?;
        personas.push(VaultPersona {
            persona: string(req(p, "persona", &path)?, &format!("{path}.persona"))?,
            present: boolean(req(p, "present", &path)?, &format!("{path}.present"))?,
            identity: boolean(req(p, "identity", &path)?, &format!("{path}.identity"))?,
            secrets: count(req(p, "secrets", &path)?, &format!("{path}.secrets"))?,
            undecryptable: strings(
                req(p, "undecryptable", &path)?,
                &format!("{path}.undecryptable"),
            )?,
            healthy: boolean(req(p, "healthy", &path)?, &format!("{path}.healthy"))?,
            detail: string(req(p, "detail", &path)?, &format!("{path}.detail"))?,
        });
    }
    Ok(VaultReport {
        healthy: boolean(req(o, "healthy", "vault")?, "vault.healthy")?,
        personas,
    })
}

fn nightly(v: &Value) -> Result<NightlyReport, String> {
    let o = obj(v, "nightly")?;
    let health = match string(req(o, "health", "nightly")?, "nightly.health")?.as_str() {
        "ok" => NightlyHealth::Ok,
        "running" => NightlyHealth::Running,
        "warning" => NightlyHealth::Warning,
        "error" => NightlyHealth::Error,
        other => return Err(format!("nightly.health: unknown health `{other}`")),
    };
    Ok(NightlyReport {
        last_run: opt_string(o, "last_run", "nightly")?,
        last_status: opt_string(o, "last_status", "nightly")?,
        errors: match o.get("errors") {
            None | Some(Value::Null) => None,
            Some(v) => Some(strings(v, "nightly.errors")?),
        },
        age_hours: match o.get("age_hours") {
            None | Some(Value::Null) => None,
            Some(v) => Some(number(v, "nightly.age_hours")?),
        },
        health,
        detail: string(req(o, "detail", "nightly")?, "nightly.detail")?,
        backlog: count(req(o, "backlog", "nightly")?, "nightly.backlog")?,
        oldest_pending: opt_string(o, "oldest_pending", "nightly")?,
    })
}

fn memory_db(v: &Value) -> Result<MemoryDbReport, String> {
    let o = obj(v, "memory_db")?;
    Ok(MemoryDbReport {
        path: string(req(o, "path", "memory_db")?, "memory_db.path")?,
        healthy: boolean(req(o, "healthy", "memory_db")?, "memory_db.healthy")?,
        detail: string(req(o, "detail", "memory_db")?, "memory_db.detail")?,
        bytes: count(req(o, "bytes", "memory_db")?, "memory_db.bytes")? as u64,
        // The document carries the restore points themselves; the screen shows
        // how many verified snapshots exist.
        restore_points: list(
            req(o, "restore_points", "memory_db")?,
            "memory_db.restore_points",
        )?
        .len(),
        newest_good: opt_string(o, "newest_good", "memory_db")?,
        unretired_drawers: strings(
            req(o, "unretired_drawers", "memory_db")?,
            "memory_db.unretired_drawers",
        )?,
    })
}

fn service_logs(v: &Value) -> Result<ServiceLogsReport, String> {
    let o = obj(v, "service_logs")?;
    Ok(ServiceLogsReport {
        dir: string(req(o, "dir", "service_logs")?, "service_logs.dir")?,
        bytes: count(req(o, "bytes", "service_logs")?, "service_logs.bytes")? as u64,
        max_bytes: count(
            req(o, "max_bytes", "service_logs")?,
            "service_logs.max_bytes",
        )? as u64,
        keep: count(req(o, "keep", "service_logs")?, "service_logs.keep")? as u32,
        over_cap: strings(req(o, "over_cap", "service_logs")?, "service_logs.over_cap")?,
    })
}

fn capture(v: &Value) -> Result<CaptureReport, String> {
    let o = obj(v, "capture")?;
    Ok(CaptureReport {
        window_hours: count(req(o, "window_hours", "capture")?, "capture.window_hours")? as u32,
        user_turns: count(req(o, "user_turns", "capture")?, "capture.user_turns")?,
        captures: count(req(o, "captures", "capture")?, "capture.captures")?,
        dry_day: boolean(req(o, "dry_day", "capture")?, "capture.dry_day")?,
    })
}

fn embeddings(v: &Value) -> Result<EmbeddingsReport, String> {
    let o = obj(v, "embeddings")?;
    Ok(EmbeddingsReport {
        provider: string(req(o, "provider", "embeddings")?, "embeddings.provider")?,
        semantic_search: boolean(
            req(o, "semantic_search", "embeddings")?,
            "embeddings.semantic_search",
        )?,
    })
}

fn update(v: &Value) -> Result<UpdateReport, String> {
    let o = obj(v, "update")?;
    Ok(UpdateReport {
        channel: string(req(o, "channel", "update")?, "update.channel")?,
        version: string(req(o, "version", "update")?, "update.version")?,
    })
}

fn systemd(v: &Value) -> Result<SystemdReport, String> {
    let o = obj(v, "systemd")?;
    Ok(SystemdReport {
        missing_unit_files: strings(
            req(o, "missing_unit_files", "systemd")?,
            "systemd.missing_unit_files",
        )?,
        drifted_unit_files: strings(
            req(o, "drifted_unit_files", "systemd")?,
            "systemd.drifted_unit_files",
        )?,
        inactive_timers: strings(
            req(o, "inactive_timers", "systemd")?,
            "systemd.inactive_timers",
        )?,
        repaired: boolean(req(o, "repaired", "systemd")?, "systemd.repaired")?,
    })
}

fn timers(v: &Value) -> Result<TimersReport, String> {
    let o = obj(v, "timers")?;
    Ok(TimersReport {
        heartbeat: timer_state(req(o, "heartbeat", "timers")?, "timers.heartbeat")?,
        tick: timer_state(req(o, "tick", "timers")?, "timers.tick")?,
    })
}

fn timer_state(v: &Value, path: &str) -> Result<TimerState, String> {
    let o = obj(v, path)?;
    Ok(TimerState {
        last_fired: opt_string(o, "last_fired", path)?,
        age_minutes: match o.get("age_minutes") {
            None | Some(Value::Null) => None,
            Some(v) => Some(minutes(v, &format!("{path}.age_minutes"))?),
        },
        stale: boolean(req(o, "stale", path)?, &format!("{path}.stale"))?,
        threshold_minutes: minutes(
            req(o, "threshold_minutes", path)?,
            &format!("{path}.threshold_minutes"),
        )?,
    })
}

fn maintenance(v: &Value) -> Result<Vec<MaintenanceEntry>, String> {
    let mut entries = Vec::new();
    for (i, e) in list(v, "maintenance")?.iter().enumerate() {
        let path = format!("maintenance[{i}]");
        let e = obj(e, &path)?;
        entries.push(MaintenanceEntry {
            persona: string(req(e, "persona", &path)?, &format!("{path}.persona"))?,
            last_heartbeat: opt_string(e, "last_heartbeat", &path)?,
            heartbeat_age_minutes: match e.get("heartbeat_age_minutes") {
                None | Some(Value::Null) => None,
                Some(v) => Some(minutes(v, &format!("{path}.heartbeat_age_minutes"))?),
            },
            heartbeat_stale: boolean(
                req(e, "heartbeat_stale", &path)?,
                &format!("{path}.heartbeat_stale"),
            )?,
            nightly_backlog: count(
                req(e, "nightly_backlog", &path)?,
                &format!("{path}.nightly_backlog"),
            )?,
        });
    }
    Ok(entries)
}

fn default_persona(v: &Value) -> Result<DefaultPersonaReport, String> {
    let o = obj(v, "default_persona")?;
    Ok(DefaultPersonaReport {
        resolved: string(
            req(o, "resolved", "default_persona")?,
            "default_persona.resolved",
        )?,
        provenance: string(
            req(o, "provenance", "default_persona")?,
            "default_persona.provenance",
        )?,
        exists: boolean(
            req(o, "exists", "default_persona")?,
            "default_persona.exists",
        )?,
        served: boolean(
            req(o, "served", "default_persona")?,
            "default_persona.served",
        )?,
        defect: opt_string(o, "defect", "default_persona")?,
        mcp_servers: count(
            req(o, "mcp_servers", "default_persona")?,
            "default_persona.mcp_servers",
        )?,
        mcp_error: opt_string(o, "mcp_error", "default_persona")?,
        mcp_elsewhere: strings(
            req(o, "mcp_elsewhere", "default_persona")?,
            "default_persona.mcp_elsewhere",
        )?,
        healthy: boolean(
            req(o, "healthy", "default_persona")?,
            "default_persona.healthy",
        )?,
        detail: string(
            req(o, "detail", "default_persona")?,
            "default_persona.detail",
        )?,
    })
}

fn harnesses(v: &Value) -> Result<HarnessesReport, String> {
    let o = obj(v, "harnesses")?;
    let mut checks = Vec::new();
    for (i, c) in list(req(o, "checks", "harnesses")?, "harnesses.checks")?
        .iter()
        .enumerate()
    {
        let path = format!("harnesses.checks[{i}]");
        let c = obj(c, &path)?;
        checks.push(HarnessCheck {
            id: string(req(c, "id", &path)?, &format!("{path}.id"))?,
            bin: string(req(c, "bin", &path)?, &format!("{path}.bin"))?,
            resolved: opt_string(c, "resolved", &path)?,
        });
    }
    Ok(HarnessesReport {
        path: string(req(o, "path", "harnesses")?, "harnesses.path")?,
        checks,
    })
}

fn pi_extension(v: &Value) -> Result<PiExtensionReport, String> {
    let o = obj(v, "piExtension")?;
    Ok(PiExtensionReport {
        should_exist: boolean(
            req(o, "shouldExist", "piExtension")?,
            "piExtension.shouldExist",
        )?,
        present: boolean(req(o, "present", "piExtension")?, "piExtension.present")?,
        drifted: boolean(req(o, "drifted", "piExtension")?, "piExtension.drifted")?,
        dir: string(req(o, "dir", "piExtension")?, "piExtension.dir")?,
        // Omitted (false) when nothing was repaired.
        repaired: match o.get("repaired") {
            None | Some(Value::Null) => false,
            Some(v) => boolean(v, "piExtension.repaired")?,
        },
    })
}

fn editor_connectors(v: &Value) -> Result<Vec<EditorConnectorResult>, String> {
    let mut editors = Vec::new();
    for (i, e) in list(v, "editorConnectors")?.iter().enumerate() {
        let path = format!("editorConnectors[{i}]");
        let e = obj(e, &path)?;
        let action = match string(req(e, "action", &path)?, &format!("{path}.action"))?.as_str() {
            "not-detected" => EditorAction::NotDetected,
            "current" => EditorAction::Current,
            "registered" => EditorAction::Registered,
            "updated" => EditorAction::Updated,
            "stale" => EditorAction::Stale,
            "error" => EditorAction::Error,
            other => return Err(format!("{path}.action: unknown action `{other}`")),
        };
        let proposed_api = match opt_string(e, "proposedApi", &path)? {
            None => None,
            Some(s) => Some(match s.as_str() {
                "current" => ProposedApiStatus::Current,
                "enabled" => ProposedApiStatus::Enabled,
                "stale" => ProposedApiStatus::Stale,
                "error" => ProposedApiStatus::Error,
                other => return Err(format!("{path}.proposedApi: unknown status `{other}`")),
            }),
        };
        editors.push(EditorConnectorResult {
            editor: string(req(e, "editor", &path)?, &format!("{path}.editor"))?,
            action,
            settings_path: string(
                req(e, "settingsPath", &path)?,
                &format!("{path}.settingsPath"),
            )?,
            error: opt_string(e, "error", &path)?,
            proposed_api,
            proposed_api_error: opt_string(e, "proposedApiError", &path)?,
        });
    }
    Ok(editors)
}

// ---------------------------------------------------------------------------
// Value readers: each names the field it read, so a malformed document says
// where instead of "invalid doctor report".
// ---------------------------------------------------------------------------

fn obj<'a>(v: &'a Value, path: &str) -> Result<&'a Obj, String> {
    v.as_object()
        .ok_or_else(|| format!("{path}: expected an object"))
}

fn req<'a>(o: &'a Obj, key: &str, path: &str) -> Result<&'a Value, String> {
    o.get(key).ok_or_else(|| format!("{path}.{key}: missing"))
}

fn string(v: &Value, path: &str) -> Result<String, String> {
    v.as_str()
        .map(str::to_string)
        .ok_or_else(|| format!("{path}: expected a string"))
}

fn boolean(v: &Value, path: &str) -> Result<bool, String> {
    v.as_bool()
        .ok_or_else(|| format!("{path}: expected a boolean"))
}

fn number(v: &Value, path: &str) -> Result<f64, String> {
    v.as_f64()
        .ok_or_else(|| format!("{path}: expected a number"))
}

/// A non-negative integer count. JSON numbers arrive as f64; a fractional or
/// negative count is not a count.
fn count(v: &Value, path: &str) -> Result<usize, String> {
    let n = number(v, path)?;
    if !n.is_finite() || n < 0.0 || n.fract() != 0.0 {
        return Err(format!("{path}: expected a whole count"));
    }
    Ok(n as usize)
}

/// Whole minutes. The document carries `javaScript`-style `number` minutes;
/// the screen's report type holds whole minutes, and `doctorChecklist.ts`
/// prints `fired ${age_minutes}m ago`, which only ever shows whole numbers.
fn minutes(v: &Value, path: &str) -> Result<u32, String> {
    let n = number(v, path)?;
    if !n.is_finite() || n < 0.0 {
        return Err(format!("{path}: expected a non-negative number"));
    }
    Ok(n.round() as u32)
}

fn opt_string(o: &Obj, key: &str, path: &str) -> Result<Option<String>, String> {
    match o.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => Ok(Some(string(v, &format!("{path}.{key}"))?)),
    }
}

fn list<'a>(v: &'a Value, path: &str) -> Result<&'a Vec<Value>, String> {
    v.as_array()
        .ok_or_else(|| format!("{path}: expected an array"))
}

fn strings(v: &Value, path: &str) -> Result<Vec<String>, String> {
    list(v, path)?
        .iter()
        .enumerate()
        .map(|(i, item)| string(item, &format!("{path}[{i}]")))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::super::doctor::*;
    use super::*;

    /// A complete `doctor --json` document, shaped exactly as
    /// `doctor_cli::report` serializes one.
    const DOC: &str = r#"{
      "persona": "alice",
      "telegram": {
        "healthy": true,
        "listeners": 1,
        "personas": [
          {"persona": "alice", "stated": true, "listeners": 1, "healthy": true, "detail": "polling"}
        ]
      },
      "phantomchat": {
        "healthy": false,
        "listeners": 0,
        "personas": [
          {"persona": "alice", "stated": true, "npub": "npub1x", "relays": 2, "allowed": 3,
           "tofu": false, "listener": false, "healthy": false, "detail": "no listener"}
        ]
      },
      "vault": {
        "healthy": true,
        "personas": [
          {"persona": "alice", "present": true, "identity": true, "secrets": 5,
           "undecryptable": ["OLD_KEY"], "healthy": true, "detail": "5 secrets"}
        ]
      },
      "orphaned_tasks": {"healthy": true, "orphans": [], "detail": "none"},
      "nightly": {
        "last_run": "2026-12-24T02:00:00.000Z",
        "last_status": "ok",
        "errors": ["stage two failed"],
        "age_hours": 4.5,
        "health": "warning",
        "detail": "backlog 2",
        "backlog": 2,
        "oldest_pending": "2026-12-23"
      },
      "service_logs": {
        "dir": "/var/log/phantombot", "bytes": 100, "max_bytes": 1000, "keep": 3,
        "over_cap": ["a.log"]
      },
      "memory_db": {
        "path": "/home/u/.local/share/phantombot/memory.sqlite",
        "healthy": true, "detail": "ok", "bytes": 4096,
        "restore_points": [
          {"taken_at": "2026-12-24T03:00:00.000Z", "bytes": 4096, "path": "/b/1"},
          {"taken_at": "2026-12-23T03:00:00.000Z", "bytes": 2048, "path": "/b/2"}
        ],
        "newest_good": "2026-12-24T03:00:00.000Z",
        "unretired_drawers": ["days/2026-12-20.md"]
      },
      "capture": {"window_hours": 24, "user_turns": 12, "captures": 3, "dry_day": false},
      "embeddings": {"provider": "gemini", "semantic_search": true},
      "decision_model": {"provider": "typesafe", "model": "m", "judge_enabled": true,
        "router_enabled": false, "degraded": false, "consumers": [], "window_hours": 24,
        "detail": "new"},
      "update": {"channel": "preview", "version": "1.1.562"},
      "default_persona": {
        "resolved": "alice", "provenance": "config", "exists": true, "served": true,
        "mcp_servers": 2, "mcp_elsewhere": ["bob"], "healthy": true, "detail": "ok"
      },
      "systemd": {
        "missing_unit_files": ["a.service"], "drifted_unit_files": ["b.timer"],
        "inactive_timers": ["b.timer"], "repaired": true
      },
      "timers": {
        "heartbeat": {"last_fired": "2026-12-24T04:00:00.000Z", "age_minutes": 30.4,
                      "stale": false, "threshold_minutes": 90},
        "tick": {"stale": true, "threshold_minutes": 10}
      },
      "maintenance": [
        {"persona": "alice", "last_heartbeat": "2026-12-24T04:00:00.000Z",
         "heartbeat_age_minutes": 30, "heartbeat_stale": false, "nightly_backlog": 1,
         "nightly_oldest_pending": "2026-12-23", "nightly_last_run": "2026-12-24T02:00:00.000Z"}
      ],
      "harnesses": {"path": "/usr/bin", "checks": [
        {"id": "claude", "bin": "claude", "resolved": "/usr/bin/claude"},
        {"id": "pi", "bin": "pi"}
      ]},
      "harnessConfig": {"files": [], "warnings": []},
      "piExtension": {"shouldExist": true, "present": true, "drifted": false, "dir": "/d",
                      "repaired": true},
      "editorConnectors": [
        {"editor": "vscode", "action": "updated", "settingsPath": "/s.json",
         "proposedApi": "enabled"},
        {"editor": "zed", "action": "error", "settingsPath": "/z.json",
         "error": "denied", "proposedApiError": "unreadable"}
      ]
    }"#;

    fn parsed() -> DoctorReport {
        from_cli_json(DOC).expect("the document parses")
    }

    #[test]
    fn reads_the_channels_and_vault() {
        let r = parsed();
        assert_eq!(r.persona, "alice");
        assert!(r.telegram.healthy);
        assert_eq!(r.telegram.listeners, 1);
        assert_eq!(r.telegram.personas.len(), 1);
        assert_eq!(r.telegram.personas[0].persona, "alice");
        assert!(r.telegram.personas[0].stated);
        assert_eq!(r.telegram.personas[0].detail, "polling");

        assert!(!r.phantomchat.healthy);
        let p = &r.phantomchat.personas[0];
        assert_eq!(p.relays, 2);
        assert_eq!(p.allowed, 3);
        assert!(!p.tofu);
        assert!(!p.listener);
        assert_eq!(p.detail, "no listener");

        assert!(r.vault.healthy);
        assert_eq!(r.vault.personas[0].secrets, 5);
        assert_eq!(r.vault.personas[0].undecryptable, vec!["OLD_KEY"]);
    }

    #[test]
    fn reads_the_nightly_capture_and_memory_sections() {
        let r = parsed();
        assert_eq!(
            r.nightly.last_run.as_deref(),
            Some("2026-12-24T02:00:00.000Z")
        );
        assert_eq!(r.nightly.last_status.as_deref(), Some("ok"));
        assert_eq!(r.nightly.errors, Some(vec!["stage two failed".to_string()]));
        assert_eq!(r.nightly.age_hours, Some(4.5));
        assert_eq!(r.nightly.health, NightlyHealth::Warning);
        assert_eq!(r.nightly.detail, "backlog 2");
        assert_eq!(r.nightly.backlog, 2);
        assert_eq!(r.nightly.oldest_pending.as_deref(), Some("2026-12-23"));

        // The screen shows how MANY verified restore points exist, not their
        // paths. The document lists them.
        assert_eq!(r.memory_db.restore_points, 2);
        assert_eq!(r.memory_db.bytes, 4096);
        assert_eq!(
            r.memory_db.newest_good.as_deref(),
            Some("2026-12-24T03:00:00.000Z")
        );
        assert_eq!(r.memory_db.unretired_drawers, vec!["days/2026-12-20.md"]);

        assert_eq!(r.capture.window_hours, 24);
        assert_eq!(r.capture.user_turns, 12);
        assert_eq!(r.capture.captures, 3);
        assert!(!r.capture.dry_day);
        assert_eq!(r.embeddings.provider, "gemini");
        assert!(r.embeddings.semantic_search);
        assert_eq!(r.update.channel, "preview");
        assert_eq!(r.update.version, "1.1.562");
    }

    #[test]
    fn reads_the_optional_sections() {
        let r = parsed();
        let logs = r.service_logs.as_ref().expect("service_logs present");
        assert_eq!(logs.max_bytes, 1000);
        assert_eq!(logs.keep, 3);
        assert_eq!(logs.over_cap, vec!["a.log"]);

        let systemd = r.systemd.as_ref().expect("systemd present");
        assert_eq!(systemd.missing_unit_files, vec!["a.service"]);
        assert_eq!(systemd.drifted_unit_files, vec!["b.timer"]);
        assert_eq!(systemd.inactive_timers, vec!["b.timer"]);
        assert!(systemd.repaired);

        let timers = r.timers.as_ref().expect("timers present");
        assert_eq!(timers.heartbeat.age_minutes, Some(30));
        assert_eq!(timers.heartbeat.threshold_minutes, 90);
        assert!(!timers.heartbeat.stale);
        assert_eq!(timers.tick.last_fired, None);
        assert_eq!(timers.tick.age_minutes, None);
        assert!(timers.tick.stale);
        assert_eq!(timers.tick.threshold_minutes, 10);

        let maintenance = r.maintenance.as_ref().expect("maintenance present");
        assert_eq!(maintenance.len(), 1);
        assert_eq!(maintenance[0].persona, "alice");
        assert_eq!(maintenance[0].heartbeat_age_minutes, Some(30));
        assert_eq!(maintenance[0].nightly_backlog, 1);
        assert!(!maintenance[0].heartbeat_stale);

        let harnesses = r.harnesses.as_ref().expect("harnesses present");
        assert_eq!(harnesses.path, "/usr/bin");
        assert_eq!(
            harnesses.checks[0].resolved.as_deref(),
            Some("/usr/bin/claude")
        );
        assert_eq!(harnesses.checks[1].resolved, None);

        let pi = r.pi_extension.as_ref().expect("piExtension present");
        assert!(pi.should_exist && pi.present && pi.repaired);
        assert_eq!(pi.dir, "/d");

        let editors = r.editor_connectors.as_ref().expect("editors present");
        assert_eq!(editors[0].action, EditorAction::Updated);
        assert_eq!(editors[0].settings_path, "/s.json");
        assert_eq!(editors[0].proposed_api, Some(ProposedApiStatus::Enabled));
        assert_eq!(editors[1].action, EditorAction::Error);
        assert_eq!(editors[1].error.as_deref(), Some("denied"));
        assert_eq!(editors[1].proposed_api, None);
        assert_eq!(editors[1].proposed_api_error.as_deref(), Some("unreadable"));
        assert!(editor_connector_broken(&editors[1]));
    }

    #[test]
    fn reads_the_default_persona() {
        let d = parsed().default_persona;
        assert_eq!(d.resolved, "alice");
        assert_eq!(d.provenance, "config");
        assert!(d.exists && d.served && d.healthy);
        assert_eq!(d.defect, None);
        assert_eq!(d.mcp_servers, 2);
        assert_eq!(d.mcp_elsewhere, vec!["bob"]);
    }

    #[test]
    fn absent_optional_sections_are_none_not_errors() {
        let minimal = r#"{
          "persona": "alice",
          "telegram": {"healthy": true, "listeners": 0, "personas": []},
          "phantomchat": {"healthy": true, "listeners": 0, "personas": []},
          "vault": {"healthy": true, "personas": []},
          "nightly": {"age_hours": null, "health": "ok", "detail": "clean", "backlog": 0},
          "memory_db": {"path": "/m", "healthy": true, "detail": "ok", "bytes": 0,
                        "restore_points": [], "unretired_drawers": []},
          "capture": {"window_hours": 24, "user_turns": 0, "captures": 0, "dry_day": false},
          "embeddings": {"provider": "none", "semantic_search": false},
          "update": {"channel": "stable", "version": "1.1.562"},
          "default_persona": {"resolved": "alice", "provenance": "builtin",
                              "exists": true, "served": false, "defect": "not served",
                              "mcp_servers": 0, "mcp_elsewhere": [], "healthy": false,
                              "detail": "not served"}
        }"#;
        let r = from_cli_json(minimal).expect("the minimal document parses");
        assert_eq!(r.nightly.errors, None);
        assert_eq!(r.nightly.last_run, None);
        assert_eq!(r.nightly.age_hours, None);
        assert_eq!(r.nightly.health, NightlyHealth::Ok);
        assert_eq!(r.memory_db.restore_points, 0);
        assert_eq!(r.memory_db.newest_good, None);
        assert!(r.service_logs.is_none());
        assert!(r.systemd.is_none());
        assert!(r.timers.is_none());
        assert!(r.maintenance.is_none());
        assert!(r.harnesses.is_none());
        assert!(r.pi_extension.is_none());
        assert!(r.editor_connectors.is_none());
        assert_eq!(r.default_persona.defect.as_deref(), Some("not served"));
        // Omitted (false) when nothing was repaired.
        assert!(
            !pi_extension(&serde_json::json!({
                "shouldExist": false, "present": false, "drifted": false, "dir": "/d"
            }))
            .unwrap()
            .repaired
        );
    }

    #[test]
    fn nightly_health_maps_all_four_states() {
        for (text, want) in [
            ("ok", NightlyHealth::Ok),
            ("running", NightlyHealth::Running),
            ("warning", NightlyHealth::Warning),
            ("error", NightlyHealth::Error),
        ] {
            let v = serde_json::json!({
                "age_hours": null, "health": text, "detail": "", "backlog": 0
            });
            assert_eq!(nightly(&v).unwrap().health, want);
        }
        let v = serde_json::json!({
            "age_hours": null, "health": "purple", "detail": "", "backlog": 0
        });
        let err = nightly(&v).unwrap_err();
        assert!(err.contains("nightly.health"), "{err}");
    }

    #[test]
    fn invalid_json_is_reported_as_such() {
        let err = from_cli_json("not json").unwrap_err();
        assert!(err.starts_with("doctor report: invalid JSON:"), "{err}");
    }

    #[test]
    fn a_missing_section_names_what_is_missing() {
        let mut doc: Value = serde_json::from_str(DOC).unwrap();
        doc.as_object_mut().unwrap().remove("memory_db");
        let err = from_value(&doc).unwrap_err();
        assert_eq!(err, "doctor.memory_db: missing");
    }

    #[test]
    fn a_wrong_type_names_the_field() {
        let mut doc: Value = serde_json::from_str(DOC).unwrap();
        doc["capture"]["user_turns"] = Value::String("12".into());
        let err = from_value(&doc).unwrap_err();
        assert_eq!(err, "capture.user_turns: expected a number");

        let mut doc: Value = serde_json::from_str(DOC).unwrap();
        doc["memory_db"]["bytes"] = serde_json::json!(4096.5);
        assert_eq!(
            from_value(&doc).unwrap_err(),
            "memory_db.bytes: expected a whole count"
        );
    }

    #[test]
    fn unknown_editor_states_are_refused() {
        let mut doc: Value = serde_json::from_str(DOC).unwrap();
        doc["editorConnectors"][0]["action"] = Value::String("bogus".into());
        let err = from_value(&doc).unwrap_err();
        assert_eq!(err, "editorConnectors[0].action: unknown action `bogus`");

        let mut doc: Value = serde_json::from_str(DOC).unwrap();
        doc["editorConnectors"][0]["proposedApi"] = Value::String("bogus".into());
        let err = from_value(&doc).unwrap_err();
        assert_eq!(
            err,
            "editorConnectors[0].proposedApi: unknown status `bogus`"
        );
    }
}
