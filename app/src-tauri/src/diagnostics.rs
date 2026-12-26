//! The diagnostics log: one plain-text file a user can send us, with the
//! shell's own lines, the engine's log lines and page-freeze reports. A trimmed
//! port of the Electron app's diagnostics.ts: the log, `--log-path` and the
//! renderer heartbeat gap. Rotates once at 5 MB to `<name>.1`.

use std::{
    fs::{self, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
    sync::Mutex,
    time::{Instant, SystemTime, UNIX_EPOCH},
};

pub const LOG_FILE_NAME: &str = "phantomyard-ai.log";
const MAX_BYTES: u64 = 5 * 1024 * 1024;
/// A visible page that misses beats this long (every 5 s) is frozen.
pub const HEARTBEAT_GAP_MS: u128 = 15_000;
/// A frame probe waiting this long means painting is wedged.
pub const FRAME_WAIT_MS: u64 = 10_000;

/// Same layout as Tauri's app_log_dir, computed without an app handle so
/// `--log-path` answers instantly, even while another instance runs.
pub fn log_dir(identifier: &str) -> Option<PathBuf> {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    if cfg!(target_os = "macos") {
        return home.map(|h| h.join("Library/Logs").join(identifier));
    }
    if cfg!(windows) {
        return std::env::var_os("LOCALAPPDATA")
            .map(|d| PathBuf::from(d).join(identifier).join("logs"));
    }
    let data = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| home.map(|h| h.join(".local/share")))?;
    Some(data.join(identifier).join("logs"))
}

pub fn format_line(at_ms: u128, level: &str, event: &str, detail: &str) -> String {
    let detail = detail.replace(['\n', '\r'], " ");
    format!("{at_ms} {level} {event} {detail}\n")
}

pub struct Logger {
    path: Option<PathBuf>,
    file: Mutex<()>,
    last_beat: Mutex<Option<Instant>>,
}

fn now_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

impl Logger {
    pub fn new(dir: Option<&Path>) -> Self {
        let path = dir.and_then(|d| fs::create_dir_all(d).ok().map(|_| d.join(LOG_FILE_NAME)));
        Self {
            path,
            file: Mutex::new(()),
            last_beat: Mutex::new(None),
        }
    }

    pub fn write(&self, level: &str, event: &str, detail: &str) {
        let Some(path) = &self.path else {
            return;
        };
        let _guard = self.file.lock().unwrap();
        if fs::metadata(path)
            .map(|m| m.len() > MAX_BYTES)
            .unwrap_or(false)
        {
            let _ = fs::rename(path, path.with_extension("log.1"));
        }
        if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(path) {
            let _ = f.write_all(format_line(now_ms(), level, event, detail).as_bytes());
        }
    }

    /// One page heartbeat. Logs a gap since the previous beat and a wedged
    /// frame probe.
    pub fn heartbeat(&self, visible: bool, frame_wait_ms: u64) {
        let now = Instant::now();
        let previous = self.last_beat.lock().unwrap().replace(now);
        if let Some(gap) = previous.map(|p| now.duration_since(p).as_millis()) {
            if visible && gap > HEARTBEAT_GAP_MS {
                self.write("W", "renderer-gap", &format!("no heartbeat for {gap} ms"));
            }
        }
        if visible && frame_wait_ms > FRAME_WAIT_MS {
            self.write(
                "W",
                "frame-wedged",
                &format!("no frame for {frame_wait_ms} ms"),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_single_lines_and_rotates() {
        let dir = tempfile::tempdir().unwrap();
        let logger = Logger::new(Some(dir.path()));
        logger.write("I", "boot", "multi\nline");
        let text = fs::read_to_string(dir.path().join(LOG_FILE_NAME)).unwrap();
        assert!(text.ends_with(" I boot multi line\n"));
        fs::write(
            dir.path().join(LOG_FILE_NAME),
            vec![b'x'; (MAX_BYTES + 1) as usize],
        )
        .unwrap();
        logger.write("I", "after", "");
        assert!(dir.path().join("phantomyard-ai.log.1").exists());
        assert!(fs::metadata(dir.path().join(LOG_FILE_NAME)).unwrap().len() < 100);
    }

    #[test]
    fn a_wedged_frame_is_logged() {
        let dir = tempfile::tempdir().unwrap();
        let logger = Logger::new(Some(dir.path()));
        logger.heartbeat(true, 0);
        logger.heartbeat(true, FRAME_WAIT_MS + 1);
        logger.heartbeat(false, FRAME_WAIT_MS + 1);
        let text = fs::read_to_string(dir.path().join(LOG_FILE_NAME)).unwrap();
        assert_eq!(text.matches("frame-wedged").count(), 1);
    }

    #[test]
    fn no_dir_is_silent() {
        Logger::new(None).write("I", "x", "y");
    }
}
