//! The doctor report (`DoctorReport` in `src/cli/doctor.ts`): one struct per
//! section, declared in the order TypeScript builds the object so `--json`
//! prints the same document.

use serde::{Serialize, Serializer};

/// A number the way `JSON.stringify` prints it (`2`, not `2.0`).
fn js_number<S: Serializer>(n: &f64, s: S) -> Result<S::Ok, S::Error> {
    if n.fract() == 0.0 && n.abs() < 9_007_199_254_740_992.0 {
        s.serialize_i64(*n as i64)
    } else {
        s.serialize_f64(*n)
    }
}

fn js_number_opt<S: Serializer>(n: &Option<f64>, s: S) -> Result<S::Ok, S::Error> {
    match n {
        Some(n) => js_number(n, s),
        None => s.serialize_none(),
    }
}

fn is_false(b: &bool) -> bool {
    !*b
}

#[derive(Debug, Clone, Serialize)]
pub struct TelegramPersona {
    pub persona: String,
    pub stated: bool,
    pub listeners: usize,
    pub healthy: bool,
    pub detail: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct TelegramReport {
    pub healthy: bool,
    pub listeners: usize,
    pub personas: Vec<TelegramPersona>,
}

#[derive(Debug, Clone, Serialize)]
pub struct PhantomchatPersona {
    pub persona: String,
    pub stated: bool,
    /// Public, so safe to print; the nsec never is.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub npub: Option<String>,
    pub relays: usize,
    pub allowed: usize,
    pub tofu: bool,
    pub listener: bool,
    pub healthy: bool,
    pub detail: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct PhantomchatReport {
    pub healthy: bool,
    pub listeners: usize,
    pub personas: Vec<PhantomchatPersona>,
}

#[derive(Debug, Clone, Serialize)]
pub struct VaultPersona {
    pub persona: String,
    pub present: bool,
    pub identity: bool,
    pub secrets: usize,
    /// NAMES (never values) of rows that would not decrypt.
    pub undecryptable: Vec<String>,
    pub healthy: bool,
    pub detail: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct VaultReport {
    pub healthy: bool,
    pub personas: Vec<VaultPersona>,
}

#[derive(Debug, Clone, Serialize)]
pub struct OrphanedTask {
    pub id: i64,
    pub persona: String,
    pub description: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct OrphanedTasksReport {
    pub healthy: bool,
    pub orphans: Vec<OrphanedTask>,
    #[serde(skip_serializing_if = "is_false")]
    pub repaired: bool,
    pub detail: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct NightlyReport {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_run: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_status: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub errors: Vec<String>,
    /// Hours since the last sweep, or null if it never ran.
    #[serde(serialize_with = "js_number_opt")]
    pub age_hours: Option<f64>,
    pub health: &'static str,
    pub detail: String,
    pub backlog: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub oldest_pending: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ServiceLogsReport {
    pub dir: String,
    pub bytes: u64,
    pub max_bytes: u64,
    pub keep: u32,
    pub over_cap: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct RestorePointReport {
    pub taken_at: String,
    pub bytes: u64,
    pub path: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct MemoryDbReport {
    pub path: String,
    pub healthy: bool,
    pub detail: String,
    pub bytes: u64,
    pub restore_points: Vec<RestorePointReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub newest_good: Option<String>,
    pub unretired_drawers: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct CaptureReport {
    pub window_hours: i64,
    pub user_turns: i64,
    pub captures: i64,
    pub dry_day: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct EmbeddingsReport {
    pub provider: String,
    pub semantic_search: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct DecisionConsumerReport {
    pub consumer: &'static str,
    pub calls: i64,
    pub fallbacks: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_ok_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_fallback_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    pub consecutive_fallbacks: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct DecisionModelReport {
    pub provider: String,
    pub model: String,
    pub judge_enabled: bool,
    pub router_enabled: bool,
    pub degraded: bool,
    #[serde(skip_serializing_if = "is_false")]
    pub key_missing: bool,
    pub consumers: Vec<DecisionConsumerReport>,
    pub window_hours: i64,
    pub detail: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct UpdateReport {
    pub channel: &'static str,
    pub version: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct DefaultPersonaReport {
    pub resolved: String,
    /// "env" | "state" | "config" | "builtin".
    pub provenance: &'static str,
    pub exists: bool,
    pub served: bool,
    /// null when usable; otherwise why it is not.
    pub defect: Option<String>,
    pub mcp_servers: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mcp_error: Option<String>,
    pub mcp_elsewhere: Vec<String>,
    pub healthy: bool,
    pub detail: String,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct SystemdReport {
    pub missing_unit_files: Vec<String>,
    pub drifted_unit_files: Vec<String>,
    pub inactive_timers: Vec<String>,
    /// True when we re-rendered or re-armed at least one thing.
    pub repaired: bool,
}

impl SystemdReport {
    pub fn clean(&self) -> bool {
        self.missing_unit_files.is_empty()
            && self.drifted_unit_files.is_empty()
            && self.inactive_timers.is_empty()
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct TimerSection {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_fired: Option<String>,
    #[serde(
        skip_serializing_if = "Option::is_none",
        serialize_with = "js_number_opt"
    )]
    pub age_minutes: Option<f64>,
    pub stale: bool,
    #[serde(serialize_with = "js_number")]
    pub threshold_minutes: f64,
}

#[derive(Debug, Clone, Serialize)]
pub struct TimersReport {
    pub heartbeat: TimerSection,
    pub tick: TimerSection,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct MaintenanceEntry {
    pub persona: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_heartbeat: Option<String>,
    #[serde(
        skip_serializing_if = "Option::is_none",
        serialize_with = "js_number_opt"
    )]
    pub heartbeat_age_minutes: Option<f64>,
    pub heartbeat_stale: bool,
    pub nightly_backlog: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub nightly_oldest_pending: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub nightly_last_run: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct HarnessesReport {
    pub path: String,
    pub checks: Vec<crate::config::harness_availability::HarnessAvailability>,
}

impl Serialize for HarnessesReport {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        use crate::config::harness_availability::StateKey;
        #[derive(Serialize)]
        struct Check<'a> {
            id: &'a str,
            bin: &'a str,
            /// `undefined` (the id itself) is omitted, `null` means "never".
            #[serde(rename = "stateKey", skip_serializing_if = "Option::is_none")]
            state_key: Option<Option<&'a str>>,
            #[serde(skip_serializing_if = "Option::is_none")]
            resolved: Option<&'a str>,
            #[serde(skip_serializing_if = "Option::is_none")]
            source: Option<&'a str>,
        }
        #[derive(Serialize)]
        struct Out<'a> {
            path: &'a str,
            checks: Vec<Check<'a>>,
        }
        Out {
            path: &self.path,
            checks: self
                .checks
                .iter()
                .map(|h| Check {
                    id: &h.id,
                    bin: &h.bin,
                    state_key: match &h.state_key {
                        StateKey::Id => None,
                        StateKey::Never => Some(None),
                        StateKey::Key(k) => Some(Some(k)),
                    },
                    resolved: h.resolved.as_deref(),
                    source: h.source.as_ref().map(|x| x.as_str()),
                })
                .collect(),
        }
        .serialize(s)
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct ConfigChange {
    pub path: String,
    pub from: String,
    pub to: String,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct ConfigFile {
    pub path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub persona: Option<String>,
    pub changes: Vec<ConfigChange>,
    pub written: bool,
    #[serde(rename = "backupPath", skip_serializing_if = "Option::is_none")]
    pub backup_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct NativeKey {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub persona: Option<String>,
    pub id: String,
    #[serde(rename = "secretName")]
    pub secret_name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    pub resolved: bool,
    /// Where this run's key came from.
    #[serde(rename = "repairedWith", skip_serializing_if = "Option::is_none")]
    pub repaired_with: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct HarnessConfigReport {
    /// ONLY config files that had something to migrate.
    pub files: Vec<ConfigFile>,
    pub warnings: Vec<String>,
    #[serde(rename = "nativeKeys", skip_serializing_if = "Vec::is_empty")]
    pub native_keys: Vec<NativeKey>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PiExtensionReport {
    pub should_exist: bool,
    pub present: bool,
    pub drifted: bool,
    pub dir: String,
    #[serde(skip_serializing_if = "is_false")]
    pub repaired: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EditorReport {
    pub editor: String,
    pub action: &'static str,
    pub settings_path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub proposed_api: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub proposed_api_error: Option<String>,
}

impl EditorReport {
    /// `editorConnectorBroken`.
    pub fn broken(&self) -> bool {
        matches!(self.action, "error" | "stale")
            || matches!(self.proposed_api, Some("error" | "stale"))
    }
}

#[derive(Debug, Clone)]
pub struct RunningClaim {
    pub id: i64,
    pub description: String,
    pub persona: String,
    pub minutes: i64,
    /// The run's own wall-clock budget, minutes (#668).
    pub budget_minutes: i64,
}

#[derive(Debug, Clone)]
pub struct StaleClaim {
    pub id: i64,
    pub description: String,
    pub persona: String,
}

#[derive(Debug, Clone)]
pub struct OverdueTask {
    pub id: i64,
    pub description: String,
    pub persona: String,
    pub overdue_minutes: i64,
}

/// Scheduled-task dispatch health (#631), warn-only and human-summary only:
/// TypeScript never puts it in the `--json` document.
#[derive(Debug, Clone, Default)]
pub struct TaskClaims {
    pub running: Vec<RunningClaim>,
    pub stale: Vec<StaleClaim>,
    pub overdue: Vec<OverdueTask>,
}

#[derive(Debug, Clone, Serialize)]
pub struct DoctorReport {
    pub persona: String,
    pub telegram: TelegramReport,
    pub phantomchat: PhantomchatReport,
    pub vault: VaultReport,
    pub orphaned_tasks: OrphanedTasksReport,
    pub nightly: NightlyReport,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub service_logs: Option<ServiceLogsReport>,
    pub memory_db: MemoryDbReport,
    pub capture: CaptureReport,
    pub embeddings: EmbeddingsReport,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub decision_model: Option<DecisionModelReport>,
    pub update: UpdateReport,
    pub default_persona: DefaultPersonaReport,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub systemd: Option<SystemdReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timers: Option<TimersReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub maintenance: Option<Vec<MaintenanceEntry>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub harnesses: Option<HarnessesReport>,
    #[serde(rename = "harnessConfig", skip_serializing_if = "Option::is_none")]
    pub harness_config: Option<HarnessConfigReport>,
    #[serde(rename = "piExtension", skip_serializing_if = "Option::is_none")]
    pub pi_extension: Option<PiExtensionReport>,
    #[serde(rename = "editorConnectors", skip_serializing_if = "Option::is_none")]
    pub editor_connectors: Option<Vec<EditorReport>>,
}
