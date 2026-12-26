//! `task selftest` — R2 (#861).
//!
//! `runTaskSelftest` (src/cli/task.ts): create a 60s self-test task that fires
//! and proves the scheduler is working. The row is the runtime's own
//! (`created_by = "selftest"`) and the prompt is a constant, never a caller's.
//!
//! Order matches the TypeScript: resolve the persona (rows only ever go to a
//! persona that exists), open the store for a write, insert, then print the
//! four lines a caller needs to watch it fire.

use crate::cli::Parsed;
use crate::localtime::format_local;
use crate::memory::config;
use crate::tasks::add;
use crate::tasks::store;
use crate::vault::{err, out, resolve};

pub fn run(p: &Parsed) -> Option<i32> {
    let requested = add::one_value(p, "persona")?.filter(|p| !p.is_empty());

    // --- resolveTaskPersona(config, input.persona, err, { requireDir: true })
    let host = resolve::host()?;
    let cfg = config::resolve()?;
    let persona = match requested.as_deref() {
        Some(p) => {
            let dir = host.personas_dir.join(p);
            resolve::check_name(p)?;
            if !dir.is_dir() {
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
        err(&format!(
            "default persona '{persona}' does not exist at {} — pass --persona or run 'phantombot persona switch'\n",
            dir.display()
        ));
        return Some(2);
    }

    let st = store::open_write(&cfg.memory_db)?;
    let now = now_ms()?;
    let local = format_local(now + 60_000);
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
