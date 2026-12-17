//! Small JSON settings files in the app data dir. Same contract as the
//! Electron app: an unreadable file degrades to defaults, and a write goes to
//! `<file>.tmp` first and is renamed into place, so a crash never leaves half
//! a file.

use serde::{de::DeserializeOwned, Serialize};
use std::{fs, path::Path};

/// Parse `file` as JSON, or `None` when it is missing or unreadable.
pub fn read_json<T: DeserializeOwned>(file: &Path) -> Option<T> {
    let text = fs::read_to_string(file).ok()?;
    serde_json::from_str(&text).ok()
}

/// Atomically replace `file` with `value` as pretty JSON.
pub fn write_json<T: Serialize>(file: &Path, value: &T) -> std::io::Result<()> {
    if let Some(dir) = file.parent() {
        fs::create_dir_all(dir)?;
    }
    let tmp = file.with_extension("json.tmp");
    let mut text = serde_json::to_string_pretty(value).map_err(std::io::Error::other)?;
    text.push('\n');
    fs::write(&tmp, text)?;
    fs::rename(&tmp, file)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_and_degrades() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("nested/settings.json");
        assert_eq!(read_json::<serde_json::Value>(&file), None);
        write_json(&file, &serde_json::json!({"a": 1})).unwrap();
        assert_eq!(
            read_json::<serde_json::Value>(&file),
            Some(serde_json::json!({"a": 1}))
        );
        assert!(!file.with_extension("json.tmp").exists());
        fs::write(&file, "{not json").unwrap();
        assert_eq!(read_json::<serde_json::Value>(&file), None);
    }
}
