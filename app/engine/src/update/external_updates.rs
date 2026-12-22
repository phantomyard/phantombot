//! Package-manager ownership detection (`src/lib/externalUpdates.ts`, R7).
//!
//! Phantombot normally updates itself: the heartbeat announces new releases
//! and `/update` / `phantombot update` swap the binary in place. That is wrong
//! when a package manager installed the binary. mise keeps each tool in its
//! own versioned directory and tracks which version is installed; an in-place
//! swap there leaves mise believing the old version is present, and mise's own
//! upgrade later replaces whatever we put down. One owner per binary — so when
//! mise owns it, phantombot stands down and points the user at `mise upgrade`.
//!
//! Detection is by path. mise installs into
//! `<MISE_DATA_DIR>/installs/<tool>/<version>/...`, with MISE_DATA_DIR
//! defaulting to `~/.local/share/mise` (and `%LOCALAPPDATA%\mise` on Windows).
//! The tool directory is `phantombot` for the registry short name, or the
//! backend-qualified form (`github-phantomyard-phantombot`) when someone
//! installs the backend spec directly. Matching the tool directory, not just
//! `/mise/installs/`, matters: a developer whose `bun` came from mise runs
//! `bun src/index.ts` and `bun test` with process.execPath under
//! `mise/installs/bun/`, and that must not read as a mise-managed phantombot.

use std::collections::BTreeMap;

use crate::js;
use crate::sandbox::windows::strip_verbatim_prefix;

/// Tool directories under `<mise data>/installs/` that name a phantombot.
const MISE_TOOL_DIRS: [&str; 4] = [
    "phantombot",
    "github-phantomyard-phantombot",
    "aqua-phantomyard-phantombot",
    "ubi-phantomyard-phantombot",
];

/// The external package manager that owns a binary's lifecycle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExternalUpdateManager {
    /// Package manager name, for messages.
    pub name: &'static str,
    /// The command the user should run instead of `/update`.
    pub upgrade_command: String,
}

impl ExternalUpdateManager {
    fn mise() -> Self {
        ExternalUpdateManager {
            name: "mise",
            upgrade_command: "mise upgrade phantombot".to_string(),
        }
    }
}

/// JS `p.replace(/\\/g, "/").replace(/\/+$/, "")`.
fn normalize(p: &str) -> String {
    p.replace('\\', "/").trim_end_matches('/').to_string()
}

/// Node's `realpathSync`: resolve symlinks best-effort; a missing file is
/// still classifiable from the path as given. `std::fs::canonicalize` returns
/// a verbatim `\\?\` prefix on Windows that Node strips, so strip it here.
fn realpath(bin_path: &str) -> Option<String> {
    std::fs::canonicalize(bin_path)
        .ok()
        .map(|p| strip_verbatim_prefix(&p.to_string_lossy()))
}

/// Returns the external manager that owns `bin_path`, or `None` when
/// phantombot owns its own updates. Pure apart from a best-effort realpath.
pub fn detect_external_update_manager(
    bin_path: &str,
    env: &BTreeMap<String, String>,
) -> Option<ExternalUpdateManager> {
    detect_external_update_manager_with(bin_path, env, &realpath)
}

/// [`detect_external_update_manager`] with an injectable realpath (tests).
pub fn detect_external_update_manager_with(
    bin_path: &str,
    env: &BTreeMap<String, String>,
    resolve: &dyn Fn(&str) -> Option<String>,
) -> Option<ExternalUpdateManager> {
    let resolved = resolve(bin_path).unwrap_or_else(|| bin_path.to_string());
    // `new Set([binPath, resolved])` — insertion order, duplicates folded.
    let mut candidates: Vec<&str> = vec![bin_path];
    if resolved != bin_path {
        candidates.push(&resolved);
    }
    for candidate in candidates {
        if is_under_mise_install(&normalize(candidate), env) {
            return Some(ExternalUpdateManager::mise());
        }
    }
    None
}

fn is_under_mise_install(path: &str, env: &BTreeMap<String, String>) -> bool {
    let mut roots: Vec<String> = Vec::new();
    if let Some(data_dir) = env.get("MISE_DATA_DIR") {
        let trimmed = js::trim(data_dir);
        if !trimmed.is_empty() {
            roots.push(format!("{}/installs/", normalize(trimmed)));
        }
    }

    for root in &roots {
        if let Some(rest) = path.strip_prefix(root.as_str()) {
            if tool_dir_after(rest) {
                return true;
            }
        }
    }

    // Default layouts: any `.../mise/installs/<tool>/...` segment.
    let marker = "/mise/installs/";
    let lower = path.to_ascii_lowercase();
    let mut from = 0usize;
    while let Some(rel) = lower[from..].find(marker) {
        let idx = from + rel;
        if tool_dir_after(&path[idx + marker.len()..]) {
            return true;
        }
        from = idx + 1;
    }
    false
}

/// `toolDirAfter(path, start)` with `rest` already sliced from `start`:
/// the next path segment must be a known mise tool directory.
fn tool_dir_after(rest: &str) -> bool {
    let Some(slash) = rest.find('/') else {
        return false;
    };
    if slash == 0 {
        return false;
    }
    let tool = rest[..slash].to_ascii_lowercase();
    MISE_TOOL_DIRS.contains(&tool.as_str())
}

/// One-line explanation used by every refused update path.
pub fn external_update_message(m: &ExternalUpdateManager) -> String {
    format!(
        "phantombot was installed by {}, which owns its updates here. Run `{}` instead.",
        m.name, m.upgrade_command
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn registry_install_under_local_share_mise_is_mise() {
        let m = detect_external_update_manager_with(
            "/home/u/.local/share/mise/installs/phantombot/1.1.510/phantombot",
            &env(&[]),
            &|_| None,
        )
        .unwrap();
        assert_eq!(m.name, "mise");
        assert_eq!(m.upgrade_command, "mise upgrade phantombot");
    }

    #[test]
    fn backend_qualified_install_dir_is_mise() {
        let m = detect_external_update_manager_with(
            "/home/u/.local/share/mise/installs/github-phantomyard-phantombot/1.1.510/bin/phantombot",
            &env(&[]),
            &|_| None,
        )
        .unwrap();
        assert_eq!(m.name, "mise");
    }

    #[test]
    fn aqua_and_ubi_backends_are_mise() {
        for tool in ["aqua-phantomyard-phantombot", "ubi-phantomyard-phantombot"] {
            let p = format!("/home/u/.local/share/mise/installs/{tool}/1.1.510/phantombot");
            assert!(detect_external_update_manager_with(&p, &env(&[]), &|_| None).is_some());
        }
    }

    #[test]
    fn custom_mise_data_dir_is_mise() {
        let m = detect_external_update_manager_with(
            "/opt/tools/installs/phantombot/latest/phantombot",
            &env(&[("MISE_DATA_DIR", "/opt/tools/")]),
            &|_| None,
        )
        .unwrap();
        assert_eq!(m.name, "mise");
    }

    #[test]
    fn mise_data_dir_is_trimmed_and_slashes_normalized() {
        for data_dir in ["  /opt/tools/  ", "/opt/tools", "/opt/tools///"] {
            assert!(
                detect_external_update_manager_with(
                    "/opt/tools/installs/phantombot/latest/phantombot",
                    &env(&[("MISE_DATA_DIR", data_dir)]),
                    &|_| None,
                )
                .is_some(),
                "data_dir {data_dir:?}"
            );
        }
    }

    #[test]
    fn empty_or_blank_mise_data_dir_is_ignored() {
        for data_dir in ["", "   "] {
            assert!(
                detect_external_update_manager_with(
                    "/opt/tools/installs/phantombot/latest/phantombot",
                    &env(&[("MISE_DATA_DIR", data_dir)]),
                    &|_| None,
                )
                .is_none(),
                "data_dir {data_dir:?}"
            );
        }
    }

    #[test]
    fn windows_separators_are_mise() {
        let m = detect_external_update_manager_with(
            r"C:\Users\u\AppData\Local\mise\installs\phantombot\1.1.510\phantombot.exe",
            &env(&[]),
            &|_| None,
        )
        .unwrap();
        assert_eq!(m.name, "mise");
    }

    #[test]
    fn normal_install_locations_are_self_managed() {
        for p in [
            "/home/u/.local/bin/phantombot",
            "/usr/local/bin/phantombot",
            r"C:\Users\u\AppData\Local\phantombot\phantombot.exe",
        ] {
            assert!(
                detect_external_update_manager_with(p, &env(&[]), &|_| None).is_none(),
                "{p}"
            );
        }
    }

    #[test]
    fn bun_from_mise_running_from_source_is_not_a_mise_managed_phantombot() {
        assert!(detect_external_update_manager_with(
            "/home/u/.local/share/mise/installs/bun/1.3.0/bin/bun",
            &env(&[]),
            &|_| None,
        )
        .is_none());
    }

    #[test]
    fn tool_dir_without_a_version_subpath_is_not_a_match() {
        assert!(detect_external_update_manager_with(
            "/home/u/.local/share/mise/installs/phantombot",
            &env(&[]),
            &|_| None,
        )
        .is_none());
    }

    #[test]
    fn temp_path_is_not_mise_managed() {
        assert!(
            detect_external_update_manager_with("/tmp/phantombot", &env(&[]), &|_| None).is_none()
        );
    }

    #[test]
    fn realpath_resolving_into_a_mise_install_is_mise() {
        // The binary path itself is a symlink in ~/.local/bin; the resolved
        // target is what mise owns.
        let m = detect_external_update_manager_with(
            "/home/u/.local/bin/phantombot",
            &env(&[]),
            &|_| Some("/home/u/.local/share/mise/installs/phantombot/1.1.510/phantombot".into()),
        )
        .unwrap();
        assert_eq!(m.name, "mise");
    }

    #[test]
    fn realpath_missing_falls_back_to_the_path_as_given() {
        let m = detect_external_update_manager_with(
            "/home/u/.local/share/mise/installs/phantombot/1.1.510/phantombot",
            &env(&[]),
            &|_| None,
        )
        .unwrap();
        assert_eq!(m.name, "mise");
    }

    #[test]
    fn marker_is_case_insensitive_and_scans_every_occurrence() {
        assert!(detect_external_update_manager_with(
            "/home/u/.local/share/MISE/INSTALLS/PHANTOMBOT/1.1.510/phantombot",
            &env(&[]),
            &|_| None,
        )
        .is_some());
        // The first occurrence is a bun install; the second is phantombot.
        assert!(detect_external_update_manager_with(
            "/home/u/.local/share/mise/installs/bun/1.3.0/local/share/mise/installs/phantombot/1.1.510/phantombot",
            &env(&[]),
            &|_| None,
        )
        .is_some());
    }

    #[test]
    fn a_lookalike_tool_dir_is_not_a_match() {
        assert!(detect_external_update_manager_with(
            "/home/u/.local/share/mise/installs/phantombot-dev/1.1.510/phantombot",
            &env(&[]),
            &|_| None,
        )
        .is_none());
    }

    #[test]
    fn message_names_the_manager_and_the_command() {
        let msg = external_update_message(&ExternalUpdateManager {
            name: "mise",
            upgrade_command: "mise upgrade phantombot".into(),
        });
        assert_eq!(
            msg,
            "phantombot was installed by mise, which owns its updates here. Run `mise upgrade phantombot` instead."
        );
    }
}
