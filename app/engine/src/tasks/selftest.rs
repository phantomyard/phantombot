//! `task selftest` — R2, behind `PHANTOMYARD_CONTRACT_ROUTE=tasks` (#861).
//!
//! `runTaskSelftest` (src/cli/task.ts): create a 60s self-test task that fires
//! and proves the scheduler is working. The row is the runtime's own
//! (`created_by = "selftest"`) and the prompt is a constant, never a caller's.
//!
//! Order matches the TypeScript: resolve the persona (rows only ever go to a
//! persona that exists), open the store for a write, insert, then print the
//! four lines a caller needs to watch it fire. A `formatLocal` Rust cannot
//! print is TypeScript's, so it is checked BEFORE the row is written.

use crate::localtime::format_local;
use crate::memory::config;
use crate::tasks::store;
use crate::vault::{err, out, parse, resolve};

pub fn run(rest: &[String]) -> Option<i32> {
    let a = parse(rest, 0, &["persona"], &[], &[])?;

    // --- resolveTaskPersona(config, input.persona, err, { requireDir: true })
    let host = resolve::host()?;
    let cfg = config::resolve(&host)?;
    let persona = match a.value("persona") {
        Some(p) => {
            let dir = host.personas_dir.join(p);
            if !resolve::plain_name(p) {
                return None;
            }
            if !dir.is_dir() {
                if dir.exists() {
                    return None; // existsSync true for a file: TS decides
                }
                err(&format!("no persona '{p}' at {}\n", dir.display()));
                return Some(2);
            }
            p.to_string()
        }
        None => host
            .env_persona
            .clone()
            .unwrap_or_else(|| host.default_persona.clone()),
    };
    let dir = host.personas_dir.join(&persona);
    if !dir.is_dir() {
        if dir.exists() || !resolve::plain_name(&persona) {
            return None;
        }
        err(&format!(
            "default persona '{persona}' does not exist at {} — pass --persona or run 'phantombot persona switch'\n",
            dir.display()
        ));
        return Some(2);
    }

    let st = store::open_write(&cfg.memory_db)?;
    let now = now_ms()?;
    // formatLocal runs on the fires-at instant; a zone/year it cannot print is
    // TypeScript's answer, so take it before anything is written.
    let local = format_local(now + 60_000)?;
    let (id, fires_at) = match st.selftest(&persona, now) {
        Ok(v) => v,
        Err(e) => {
            err(&format!("selftest failed: {e}\n"));
            return Some(1);
        }
    };
    out(&format!(
        "selftest task {id} scheduled\n  fires at: {local} ({})\n  verify with: phantombot task log {id}\n  or wait 60s and check phantombot task list\n",
        crate::js::iso(fires_at as f64)
    ));
    Some(0)
}

/// `new Date().getTime()`: the wall clock in ms.
fn now_ms() -> Option<i64> {
    let d = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?;
    i64::try_from(d.as_millis()).ok()
}
