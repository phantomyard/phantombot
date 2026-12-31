//! The human summary `phantombot doctor` prints without `--json`.

use std::fmt::Write;

use super::report::*;
use crate::config::harness_availability::missing_harnesses;
use crate::services::platform::heartbeat_status_command;

/// What the summary needs beyond the report.
pub(super) struct Extras {
    /// False when the phantomchat / vault check was skipped: no line at all.
    pub phantomchat: bool,
    pub vault: bool,
    pub task_claims: Option<TaskClaims>,
    /// A systemd boot whose user bus is missing: agent wakes cannot start.
    pub no_user_bus: bool,
}

macro_rules! line {
    ($o:expr, $($arg:tt)*) => { let _ = writeln!($o, $($arg)*); };
}

fn tick(ok: bool) -> &'static str {
    if ok {
        "ok"
    } else {
        "WARN"
    }
}

fn provenance_label(p: &str) -> &'static str {
    match p {
        "env" => "PHANTOMBOT_DEFAULT_PERSONA env",
        "state" => "state.json",
        "config" => "config.toml",
        _ => "built-in fallback",
    }
}

/// `Math.round(bytes / 1024 / 1024)`.
fn megabytes(bytes: u64) -> u64 {
    (bytes as f64 / 1024.0 / 1024.0).round() as u64
}

pub(super) fn human(r: &DoctorReport, extras: &Extras) -> String {
    let mut o = String::new();
    line!(o, "phantombot doctor — persona '{}'", r.persona);
    default_persona(&mut o, &r.default_persona);
    channels(&mut o, r, extras);
    memory(&mut o, r);
    settings(&mut o, r);
    if let Some(s) = &r.systemd {
        systemd(&mut o, s);
    }
    if let Some(t) = &r.timers {
        timer(&mut o, "heartbeat", &t.heartbeat);
        timer(&mut o, "tick", &t.tick);
    }
    if let Some(claims) = &extras.task_claims {
        task_claims(&mut o, claims);
    }
    if extras.no_user_bus {
        line!(o, "  scheduled tasks: ✗ — no systemd user bus for this account; agent wakes are NOT dispatched");
        line!(
            o,
            "    (run `loginctl enable-linger <user>` so `systemd-run --user` has a bus)"
        );
    }
    maintenance(&mut o, r.maintenance.as_deref().unwrap_or_default());
    if let Some(h) = &r.harnesses {
        harnesses(&mut o, h);
    }
    if let Some(h) = &r.harness_config {
        harness_config(&mut o, h);
    }
    if let Some(p) = &r.pi_extension {
        pi_extension(&mut o, p);
    }
    for e in r.editor_connectors.iter().flatten() {
        editor(&mut o, e);
    }
    o
}

fn default_persona(o: &mut String, d: &DefaultPersonaReport) {
    line!(
        o,
        "  default persona: {} — '{}' (from {})",
        tick(d.healthy),
        d.resolved,
        provenance_label(d.provenance)
    );
    line!(o, "    {}", d.detail);
    if d.provenance == "state" {
        line!(o, "    note: state.json OUTRANKS config.toml's default_persona — editing the TOML key will not change this");
    }
}

fn channels(o: &mut String, r: &DoctorReport, extras: &Extras) {
    let t = &r.telegram;
    line!(
        o,
        "  telegram: {} — {} listener(s) across {} persona(s)",
        tick(t.healthy),
        t.listeners,
        t.personas.len()
    );
    for e in &t.personas {
        line!(
            o,
            "    persona '{}': {} listener(s), {}",
            e.persona,
            e.listeners,
            e.detail
        );
    }
    if extras.phantomchat {
        let p = &r.phantomchat;
        if p.personas.is_empty() {
            line!(
                o,
                "  phantomchat: {} — not configured on any persona",
                tick(p.healthy)
            );
        } else {
            line!(
                o,
                "  phantomchat: {} — {} listener(s) across {} persona(s)",
                tick(p.healthy),
                p.listeners,
                p.personas.len()
            );
        }
        for e in &p.personas {
            let npub = e.npub.as_ref().map(|n| format!(" ({n})"));
            line!(
                o,
                "    persona '{}': {}{}",
                e.persona,
                e.detail,
                npub.unwrap_or_default()
            );
        }
    }
    if extras.vault {
        let v = &r.vault;
        if v.personas.is_empty() {
            line!(o, "  vault: {} — no personas to check", tick(v.healthy));
        } else {
            line!(
                o,
                "  vault: {} — {} persona(s) checked",
                tick(v.healthy),
                v.personas.len()
            );
        }
        for e in &v.personas {
            line!(o, "    persona '{}': {}", e.persona, e.detail);
        }
    }
    // Healthy and empty is silent (#632).
    let tasks = &r.orphaned_tasks;
    if !tasks.orphans.is_empty() {
        line!(o, "  tasks: {} — {}", tick(tasks.healthy), tasks.detail);
        for t in &tasks.orphans {
            line!(o, "    task {} ({}): {}", t.id, t.persona, t.description);
        }
    }
}

fn memory(o: &mut String, r: &DoctorReport) {
    let n = &r.nightly;
    let marker = match n.health {
        "ok" => "ok",
        "running" => "RUNNING",
        "warning" => "WARN",
        _ => "ERR",
    };
    let last = match (&n.last_run, n.age_hours) {
        (Some(at), Some(age)) => format!(" (last sweep {at}, {age}h ago)"),
        (Some(at), None) => format!(" (last sweep {at}, nullh ago)"),
        _ => String::new(),
    };
    line!(o, "  nightly: {marker} — {}{last}", n.detail);
    for e in &n.errors {
        line!(o, "    error: {e}");
    }
    let c = &r.capture;
    line!(
        o,
        "  capture: {} — {} capture(s), {} user turn(s) in the last {}h{}",
        tick(!c.dry_day),
        c.captures,
        c.user_turns,
        c.window_hours,
        if c.dry_day {
            " — DRY DAY: turns but no captures"
        } else {
            ""
        }
    );
    let m = &r.memory_db;
    if m.healthy {
        let newest = m.restore_points.first();
        line!(
            o,
            "  memory db: ok — {} MB, {} restore point(s){}",
            megabytes(m.bytes),
            m.restore_points.len(),
            newest
                .map(|p| format!(", newest {}", p.taken_at))
                .unwrap_or_default()
        );
        if newest.is_none() {
            line!(o, "  → no restore points yet; the next nightly sweep takes one (or run `phantombot memory backup`)");
        }
    } else {
        line!(
            o,
            "  memory db: WARN — integrity check FAILED: {}",
            m.detail
        );
        // The recovery command is printed WITH the fault: whoever reads this
        // should not have to go and find a runbook.
        match &m.newest_good {
            Some(good) => {
                line!(
                    o,
                    "  → stop phantombot, then: phantombot memory restore --from {good} --yes"
                );
            }
            None => {
                line!(o, "  → no healthy restore point found; check `phantombot memory backup --list` before overwriting anything");
            }
        }
    }
    if let Some(l) = &r.service_logs {
        let mb = (l.bytes as f64 / 1024.0 / 1024.0 * 10.0).round() / 10.0;
        let over = if l.over_cap.is_empty() {
            String::new()
        } else {
            format!(" — over cap: {}", l.over_cap.join(", "))
        };
        line!(
            o,
            "  service logs: {} — {mb} MB in {} (cap {} MB/file, keep {}){over}",
            tick(l.over_cap.is_empty()),
            l.dir,
            megabytes(l.max_bytes),
            l.keep
        );
    }
    if !m.unretired_drawers.is_empty() {
        line!(
            o,
            "  → markdown drawer(s) still on disk: {} — run `phantombot memory drawers --retire` to see what held them back",
            m.unretired_drawers.join(", ")
        );
    }
}

/// Settings are choices, not faults: none of these lines is an exit-code
/// input. The decision model alone can read DEGRADED, because its fallback is
/// otherwise invisible.
fn settings(o: &mut String, r: &DoctorReport) {
    if r.embeddings.semantic_search {
        line!(
            o,
            "  embeddings: semantic (vector) search ON — provider '{}'",
            r.embeddings.provider
        );
    } else {
        line!(o, "  embeddings: semantic (vector) search off — OKF field-weighted BM25 + link-graph expansion active. Optional: run `phantombot embedding`");
    }
    if let Some(dm) = &r.decision_model {
        line!(
            o,
            "  decision model: {} — {} '{}' · {}",
            if dm.degraded { "DEGRADED" } else { "ok" },
            dm.provider,
            dm.model,
            dm.detail
        );
        if dm.key_missing {
            line!(o, "  → every call falls back to the harness judge / keyword scorer until the key resolves. Store it with `phantombot decision-model`; screening and routing still work meanwhile");
        } else if dm.degraded {
            line!(o, "  → falling back to the harness judge / keyword scorer on those calls (last {}h). Check the key with `phantombot decision-model` and the provider's status; screening and routing still work meanwhile", dm.window_hours);
        }
    }
    line!(
        o,
        "  update: on {}, {} channel — {}",
        r.update.version,
        r.update.channel,
        if r.update.channel == "preview" {
            "installs every Preview release (`update_channel` in config.toml)"
        } else {
            "installs only promoted releases"
        }
    );
    if r.nightly.backlog > 0 {
        line!(
            o,
            "  → {} date(s) pending; the next `phantombot nightly` sweep picks them up automatically",
            r.nightly.backlog
        );
    }
}

fn systemd(o: &mut String, s: &SystemdReport) {
    if s.clean() {
        line!(
            o,
            "  systemd: ok — all unit files present and current, all timers active{}",
            if s.repaired {
                " (re-armed a stalled timer)"
            } else {
                ""
            }
        );
        return;
    }
    let bits: Vec<String> = [
        ("missing", &s.missing_unit_files),
        ("drifted", &s.drifted_unit_files),
        ("inactive", &s.inactive_timers),
    ]
    .into_iter()
    .filter(|(_, names)| !names.is_empty())
    .map(|(label, names)| format!("{label}: {}", names.join(", ")))
    .collect();
    line!(o, "  systemd: WARN — {}", bits.join("; "));
    if s.repaired {
        line!(
            o,
            "  → re-rendered units and re-armed timers (no restart needed)"
        );
    } else {
        line!(o, "  → run `phantombot install` to repair");
    }
}

fn timer(o: &mut String, label: &str, t: &TimerSection) {
    match &t.last_fired {
        None => {
            line!(
                o,
                "  {label}: {} — never recorded (threshold {}m) — timer may not be installed or has not fired since the marker was added",
                tick(!t.stale),
                t.threshold_minutes
            );
        }
        Some(at) => {
            line!(
                o,
                "  {label}: {} — last fired {at} ({}m ago, threshold {}m){}",
                tick(!t.stale),
                t.age_minutes.unwrap_or_default(),
                t.threshold_minutes,
                if t.stale { " — STALE" } else { "" }
            );
        }
    }
}

fn task_claims(o: &mut String, claims: &TaskClaims) {
    for t in &claims.running {
        line!(
            o,
            "  scheduled tasks: {} — task {} \"{}\" ({}) claimed {}m ago (budget {}m)",
            tick(t.minutes <= t.budget_minutes),
            t.id,
            t.description,
            t.persona,
            t.minutes,
            t.budget_minutes
        );
    }
    for t in &claims.stale {
        line!(
            o,
            "  scheduled tasks: WARN — task {} \"{}\" ({}) has a STALE claim (runner died); the next tick reclaims it",
            t.id,
            t.description,
            t.persona
        );
    }
    for t in &claims.overdue {
        line!(
            o,
            "  scheduled tasks: WARN — task {} \"{}\" ({}) overdue {}m past its schedule",
            t.id,
            t.description,
            t.persona,
            t.overdue_minutes
        );
    }
}

fn maintenance(o: &mut String, entries: &[MaintenanceEntry]) {
    if entries.is_empty() {
        return;
    }
    line!(o, "  maintenance per persona:");
    for m in entries {
        let heartbeat = match m.last_heartbeat {
            None => "heartbeat never fired".to_string(),
            Some(_) => format!(
                "heartbeat {}m ago{}",
                m.heartbeat_age_minutes.unwrap_or_default(),
                if m.heartbeat_stale { " — STALE" } else { "" }
            ),
        };
        let nightly = if m.nightly_backlog > 0 {
            format!(
                "nightly {} date(s) pending (oldest {})",
                m.nightly_backlog,
                m.nightly_oldest_pending.as_deref().unwrap_or("undefined")
            )
        } else {
            "nightly ledger current".to_string()
        };
        line!(
            o,
            "    {}: {} — {heartbeat}; {nightly}",
            m.persona,
            tick(!m.heartbeat_stale && m.nightly_backlog == 0)
        );
    }
    let stale: Vec<&str> = entries
        .iter()
        .filter(|m| m.heartbeat_stale)
        .map(|m| m.persona.as_str())
        .collect();
    if !stale.is_empty() {
        line!(
            o,
            "  → {}: heartbeat maintenance is behind — check `{}`",
            stale.join(", "),
            heartbeat_status_command("<persona>", None)
        );
    }
}

fn harnesses(o: &mut String, h: &HarnessesReport) {
    let missing = missing_harnesses(&h.checks);
    if missing.is_empty() {
        let found: Vec<String> = h
            .checks
            .iter()
            .map(|c| format!("{}: {}", c.id, c.resolved.as_deref().unwrap_or_default()))
            .collect();
        line!(o, "  harnesses: ok — {}", found.join("; "));
        return;
    }
    let gone: Vec<String> = missing
        .iter()
        .map(|c| format!("{}: '{}' not found", c.id, c.bin))
        .collect();
    line!(o, "  harnesses: WARN — {}", gone.join("; "));
    line!(o, "  → fix the harness install, set PHANTOMBOT_<HARNESS>_BIN to an absolute path, or put a stable shim on the service PATH");
}

fn harness_config(o: &mut String, r: &HarnessConfigReport) {
    for f in &r.files {
        let place = match &f.persona {
            Some(p) => format!("persona '{p}'"),
            None => "host config".to_string(),
        };
        let status = if f.error.is_some() {
            "WARN"
        } else if f.written {
            "migrated"
        } else {
            "pending"
        };
        line!(o, "  harness config ({place}): {status} — {}", f.path);
        for c in &f.changes {
            line!(o, "    {}: {} → {} ({})", c.path, c.from, c.to, c.reason);
        }
        if let Some(backup) = &f.backup_path {
            line!(o, "    backup: {backup}");
        }
        if let Some(e) = &f.error {
            line!(o, "    → {e}");
        } else if !f.written {
            line!(o, "    → run `phantombot doctor` without --no-repair to write it (startup already maps it in memory)");
        }
    }
    for k in &r.native_keys {
        let place = match &k.persona {
            Some(p) => format!("persona '{p}'"),
            None => "default chain".to_string(),
        };
        if k.resolved {
            let how = k.repaired_with.as_ref().map(|h| format!(" ({h})"));
            line!(
                o,
                "  native key ({place}, {}): OK — {}{}",
                k.id,
                k.secret_name,
                how.unwrap_or_default()
            );
        } else {
            line!(
                o,
                "  native key ({place}, {}): FAIL — no API key found for provider '{}' and native never reads the host's own pi configuration",
                k.id,
                k.provider.as_deref().unwrap_or("?")
            );
            line!(
                o,
                "    → run `phantombot doctor --fix` (or Configure → Brain) and paste the {} API key once; it is saved for every native brain ({})",
                k.provider.as_deref().unwrap_or_default(),
                k.secret_name
            );
        }
    }
    for w in &r.warnings {
        line!(o, "  harness: WARN — {w}");
    }
}

fn pi_extension(o: &mut String, r: &PiExtensionReport) {
    let dir = &r.dir;
    let (ok, text) = match (r.should_exist, r.present, r.repaired) {
        // No routable capability configured: the desired state is absence.
        (false, false, _) => (true, "no routing capability configured; managed capability-routing extension correctly absent".to_string()),
        (false, true, true) => (true, format!("removed stale capability-routing extension at {dir} (no routing capability configured)")),
        (false, true, false) => (false, format!("stale capability-routing extension present at {dir} but no routing capability configured — run `phantombot doctor` to remove it")),
        // `present` is the state BEFORE the repair, so a first stamp reads
        // WARN once, exactly as TypeScript prints it.
        (true, false, true) => (false, format!("stamped managed capability-routing extension into {dir}")),
        (true, false, false) => (false, format!("managed capability-routing extension missing at {dir} — run `phantombot doctor` (or restart) to stamp it")),
        (true, true, repaired) if r.drifted => (repaired, if repaired {
            format!("re-stamped drifted capability-routing extension at {dir}")
        } else {
            format!("managed capability-routing extension drifted at {dir} — run `phantombot doctor` to re-stamp")
        }),
        (true, true, _) => (true, format!("managed capability-routing extension present and current at {dir}")),
    };
    line!(o, "  pi extension: {} — {text}", tick(ok));
}

fn editor(o: &mut String, e: &EditorReport) {
    let at = &e.settings_path;
    let error = |e: &Option<String>| e.as_ref().map(|e| format!(" — {e}")).unwrap_or_default();
    let text = match e.action {
        "not-detected" => "not installed on this machine; nothing to register".to_string(),
        "current" => format!("registered and current in {at}"),
        "registered" => format!("registered phantombot in {at}"),
        "updated" => format!("updated phantombot registration (binary path changed) in {at}"),
        "stale" => format!("registration missing or out of date in {at} — run `phantombot doctor` (without --no-repair) or restart to fix"),
        _ => format!("could not register in {at}{}", error(&e.error)),
    };
    line!(o, "  editor ({}): {} — {text}", e.editor, tick(!e.broken()));
    // VS Code's proposed-api allow-list: silent when already current, or when
    // the editor has no such concept.
    match e.proposed_api {
        Some("enabled") => {
            line!(o, "    proposed-api: allow-listed in ~/.vscode/argv.json — restart VS Code to activate");
        }
        Some("stale") => {
            line!(o, "    proposed-api: NOT allow-listed in ~/.vscode/argv.json — extension falls back to the `@phantombot` participant instead of a native chat session; run `phantombot doctor` (without --no-repair) to fix");
        }
        Some("error") => {
            line!(
                o,
                "    proposed-api: could not be allow-listed{}",
                error(&e.proposed_api_error)
            );
        }
        _ => {}
    }
}
