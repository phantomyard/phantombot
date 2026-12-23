//! The text `task list|show|log` print (src/cli/task.ts `formatTaskOneLine`,
//! `formatTaskFull`, `formatTaskRun`). `None` = a part only TypeScript can
//! print the same (a local time, see [`crate::localtime`]).

use super::store::{Claim, Run, Task};
use crate::js::iso;
use crate::localtime::format_local;

fn local(ms: i64) -> Option<String> {
    format_local(ms)
}

fn truthy(s: &Option<String>) -> Option<&str> {
    s.as_deref().filter(|c| !c.is_empty())
}

/// `os.hostname()`.
#[cfg(unix)]
pub fn hostname() -> Option<String> {
    let mut buf = [0u8; 256];
    // SAFETY: gethostname writes at most buf.len() bytes into our buffer.
    if unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) } != 0 {
        return None;
    }
    let end = buf.iter().position(|b| *b == 0)?;
    String::from_utf8(buf[..end].to_vec()).ok()
}

#[cfg(not(unix))]
pub fn hostname() -> Option<String> {
    None
}

/// `claimIsStale(claim)` without a clock: a claim from another host is
/// never stale; on this host, stale only when the pid is gone.
fn stale(c: &Claim, me: &str) -> bool {
    c.host == me && !crate::liveness::is_alive(c.pid)
}

/// `formatTaskOneLine`.
pub fn one_line(t: &Task, me: &str) -> Option<String> {
    let flag = if t.active { "" } else { " [inactive]" };
    let kind = if t.one_off { "once" } else { "recur" };
    let mode = format!(
        "{}{}{}",
        if truthy(&t.command).is_some() {
            " command"
        } else {
            ""
        },
        if t.trusted { " trusted" } else { "" },
        truthy(&t.deliver_to)
            .map(|d| format!(" group={d}"))
            .unwrap_or_default()
    );
    let running = match &t.claim {
        None => String::new(),
        Some(c) if stale(c, me) => "  claim=STALE (runner died; next tick reclaims)".into(),
        Some(c) => format!("  running={}", local(c.claimed_at)?),
    };
    let schedule = if t.schedule.is_empty() {
        String::new()
    } else {
        format!("  schedule={}", t.schedule)
    };
    Some(format!(
        "[{}] {}{flag}  type={kind}{mode}  next={}  runs={}{schedule}{running}",
        t.id,
        t.description,
        local(t.next_run_at)?,
        t.run_count
    ))
}

/// `formatTaskFull`.
pub fn full(t: &Task) -> Option<String> {
    let mut s = String::new();
    s += &format!("id:           {}\n", t.id);
    s += &format!("description:  {}\n", t.description);
    s += &format!("persona:      {}\n", t.persona);
    s += &format!(
        "type:         {}\n",
        if t.one_off { "one-off" } else { "recurring" }
    );
    let schedule = if t.schedule.is_empty() {
        "(none — one-off)"
    } else {
        &t.schedule
    };
    s += &format!("schedule:     {schedule}\n");
    s += &format!("active:       {}\n", t.active);
    if t.trusted {
        s += "trust:        trusted (no judge, no sandbox)\n";
    }
    if let Some(target) = truthy(&t.deliver_to) {
        s += &format!("delivery:     {target}\n");
    }
    s += &format!("created:      {}\n", iso(t.created_at as f64));
    if let Some(c) = &t.claim {
        s += &format!(
            "claim:        since {} (host {}, pid {})\n",
            iso(c.claimed_at as f64),
            c.host,
            c.pid
        );
    }
    let last = match t.last_run_at {
        Some(ms) => local(ms)?,
        None => "(never)".into(),
    };
    s += &format!("last run:     {last}\n");
    s += &format!("next run:     {}\n", local(t.next_run_at)?);
    s += &format!("runs:         {}", t.run_count);
    if let Some(m) = t.max_runs {
        s += &format!(" / {m} max");
    }
    s += "\n";
    s += &format!("next review:  {}\n", local(t.next_review_at)?);
    if let Some(e) = t.expires_at {
        s += &format!("expires:      {}\n", local(e)?);
    }
    s += &format!("reviews:      {}\n", t.review_count);
    if let Some(cmd) = truthy(&t.command) {
        s += &format!("--- command ---\n{cmd}\n");
        if !t.command_env_names.is_empty() {
            s += &format!("secrets:      {}\n", t.command_env_names.join(", "));
        }
    }
    s += &format!("--- prompt ---\n{}\n", t.prompt);
    Some(s)
}

/// `formatTaskRun`.
pub fn run(r: &Run) -> Option<String> {
    let flag = match r.status.as_str() {
        "error" => " !ERR",
        "held" => " !HELD",
        _ => "",
    };
    let delivered = if r.delivered { " [notified]" } else { "" };
    Some(format!(
        "  {}  {}  exit={}{flag}{delivered}\n    {}",
        iso(r.fired_at as f64),
        r.status,
        r.exit_code,
        utf16_prefix(&r.output_excerpt, 120)
    ))
}

/// `s.slice(0, n)` as written to stdout: a surrogate pair cut in half leaves
/// a lone high surrogate, which Bun writes as U+FFFD.
pub fn utf16_prefix(s: &str, n: usize) -> String {
    let mut out = String::new();
    let mut units = 0;
    for c in s.chars() {
        let w = c.len_utf16();
        if units + w > n {
            if units < n {
                out.push('\u{FFFD}');
            }
            break;
        }
        units += w;
        out.push(c);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slices_like_javascript() {
        assert_eq!(utf16_prefix("abc", 2), "ab");
        assert_eq!(utf16_prefix("ab😀c", 3), "ab\u{FFFD}");
        assert_eq!(utf16_prefix("ab😀c", 4), "ab😀");
        assert_eq!(utf16_prefix("ab😀c", 2), "ab");
        assert_eq!(utf16_prefix("é", 120), "é");
    }

    #[test]
    fn a_run_line() {
        let r = Run {
            fired_at: 1_797_782_700_000,
            status: "held".into(),
            exit_code: 0,
            output_excerpt: "x".repeat(130),
            delivered: true,
        };
        assert_eq!(
            run(&r).unwrap(),
            format!(
                "  2026-12-20T16:05:00.000Z  held  exit=0 !HELD [notified]\n    {}",
                "x".repeat(120)
            )
        );
    }
}
