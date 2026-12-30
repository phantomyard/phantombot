//! Handoffs this phantom sent, until its listener has counted them.
//!
//! Teammates count our handoffs as they arrive; we count them from here. The
//! sender writes the note BEFORE it publishes, and the listener settles the
//! notes before it judges the next message, so an answer to a handoff can never
//! be judged without it. Files, because a background run and `group post` are
//! other processes than the listener; the relays' copy of our own message can
//! arrive after the answer to it.
use std::{
    path::{Path, PathBuf},
    sync::LazyLock,
    time::Duration,
};

use serde_json::{json, Value};
use tokio::time::Instant;

use crate::log;

const DIR: &str = "phantomchat-handoffs";

/// One message of ours the listener has yet to count.
pub struct OwnHandoff {
    path: PathBuf,
    pub text: String,
    /// When it was noted: just before it went out.
    pub sent: Instant,
}

/// Nanoseconds on the clock behind `Instant`. Unlike an `Instant` it can be
/// written down for another process, and unlike the wall clock nobody can set
/// it, so a note never changes places with the messages around it.
#[cfg(unix)]
pub(super) fn clock() -> u64 {
    #[cfg(target_vendor = "apple")]
    const CLOCK: libc::clockid_t = libc::CLOCK_UPTIME_RAW;
    #[cfg(not(target_vendor = "apple"))]
    const CLOCK: libc::clockid_t = libc::CLOCK_MONOTONIC;
    let mut now = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: it only fills in the struct it is given.
    unsafe { libc::clock_gettime(CLOCK, &mut now) };
    now.tv_sec as u64 * 1_000_000_000 + now.tv_nsec as u64
}

#[cfg(windows)]
pub(super) fn clock() -> u64 {
    #[link(name = "kernel32")]
    extern "system" {
        fn QueryPerformanceCounter(count: *mut i64) -> i32;
        fn QueryPerformanceFrequency(per_second: *mut i64) -> i32;
    }
    let (mut count, mut per_second) = (0, 0);
    // SAFETY: each only fills in the integer it is given.
    unsafe {
        QueryPerformanceCounter(&mut count);
        QueryPerformanceFrequency(&mut per_second);
    }
    (count as u128 * 1_000_000_000 / per_second.max(1) as u128) as u64
}

/// The `Instant` of a `clock` reading. Both are read once, so the same note is
/// always the same moment; the `Instant` first, so if anything a note is early
/// and never falls behind the answer to it.
fn instant(clock_ns: u64) -> Instant {
    static BOTH: LazyLock<(Instant, u64)> = LazyLock::new(|| (Instant::now(), clock()));
    let (at, read) = *BOTH;
    match clock_ns.checked_sub(read) {
        Some(later) => at + Duration::from_nanos(later),
        None => at
            .checked_sub(Duration::from_nanos(read - clock_ns))
            .unwrap_or(at),
    }
}

/// Note a group message we are about to publish. Best effort: a note that
/// cannot be written never stops the message. A send that then fails has still
/// spent its handoff, which errs towards pausing.
pub fn note(persona_dir: &Path, group_id: &str, text: &str) {
    // Most messages name nobody; the listener's roster decides about the rest.
    if !text.contains('@') {
        return;
    }
    let dir = persona_dir.join(DIR);
    let written = private_dir(&dir).and_then(|()| {
        crate::turn::cooldown_persist::write_file_atomic(
            &dir.join(format!("{:032x}.json", rand::random::<u128>())),
            &json!({"group": group_id, "text": text, "at": clock()}).to_string(),
        )
    });
    if let Err(error) = written {
        log::warn(
            "phantomchat: could not note our own handoff",
            &[("error", json!(error.to_string()))],
        );
    }
}

/// The notes for one group. They stay until `settle`, so a message that is
/// delivered again counts them again from the same starting point.
pub fn pending(persona_dir: &Path, group_id: &str) -> Vec<OwnHandoff> {
    files(persona_dir)
        .filter_map(|path| {
            let note: Value = serde_json::from_slice(&std::fs::read(&path).ok()?).ok()?;
            (note["group"] == group_id).then(|| OwnHandoff {
                sent: instant(note["at"].as_u64().unwrap_or_default()),
                text: note["text"].as_str().unwrap_or_default().to_owned(),
                path,
            })
        })
        .collect()
}

/// These are in the group's budget now.
pub fn settle(counted: Vec<OwnHandoff>) {
    for note in counted {
        let _ = std::fs::remove_file(note.path);
    }
}

/// A listener starts with a full budget: what was sent before it is not owed.
pub fn forget_all(persona_dir: &Path) {
    for path in files(persona_dir) {
        let _ = std::fs::remove_file(path);
    }
}

fn files(persona_dir: &Path) -> impl Iterator<Item = PathBuf> {
    std::fs::read_dir(persona_dir.join(DIR))
        .into_iter()
        .flatten()
        .filter_map(|entry| Some(entry.ok()?.path()))
        .filter(|path| path.extension().is_some_and(|ext| ext == "json"))
}

/// The notes carry message text, so only this user may read them.
fn private_dir(dir: &Path) -> std::io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(dir)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_note_waits_for_its_own_group_until_it_is_settled() {
        let dir = tempfile::tempdir().unwrap();
        note(dir.path(), "room", "nobody named");
        assert!(!dir.path().join(DIR).exists());
        note(dir.path(), "room", "@Lena review");
        note(dir.path(), "other", "@Lena later");
        for _ in 0..2 {
            let waiting = pending(dir.path(), "room");
            assert_eq!(waiting.len(), 1);
            assert_eq!(waiting[0].text, "@Lena review");
        }
        settle(pending(dir.path(), "room"));
        assert!(pending(dir.path(), "room").is_empty());
        assert_eq!(pending(dir.path(), "other").len(), 1);
        forget_all(dir.path());
        assert!(pending(dir.path(), "other").is_empty());
    }

    /// Notes and arrivals are one sequence, whatever the wall clock does.
    #[test]
    fn a_note_keeps_its_place_among_arrivals() {
        let dir = tempfile::tempdir().unwrap();
        let mut last = Instant::now();
        for _ in 0..3 {
            // The two clocks are read a moment apart, see `instant`.
            std::thread::sleep(Duration::from_millis(100));
            note(dir.path(), "room", "@Lena review");
            let answered = Instant::now();
            let noted = pending(dir.path(), "room");
            assert!(last < noted[0].sent && noted[0].sent <= answered);
            assert_eq!(noted[0].sent, pending(dir.path(), "room")[0].sent);
            settle(noted);
            last = answered;
        }
    }
}
