//! `engine.harnesses` (`src/engine/harnesses.ts`): which brains this machine
//! can run, for an application's own setup UI.
//!
//! Host CLIs are found by the detector the wizard, `doctor` and the daemon use
//! (`resolve_harness_availability`), so an app never offers a harness the
//! engine would then fail to find. Detection only: nothing is stored, and
//! signing in belongs to each CLI, so its sign-in state is not reported.

use std::collections::BTreeMap;
use std::time::Duration;

use serde_json::{json, Value};

use crate::config::{
    harness_availability::resolve_harness_availability, pi_models::with_command_dir_on_path, Config,
};
use crate::init_cli::version_output;
use crate::js;
use crate::windows_path::{with_windows_login_path, WindowsLoginPathOptions};

/// (id, label, how to sign in), in menu order.
const HOST_HARNESSES: [(&str, &str, &str); 3] = [
    ("claude", "Claude Code", "claude auth login"),
    ("codex", "Codex", "codex login"),
    ("pi-host", "Pi", "pi"),
];
const VERSION_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_VERSION_CHARS: usize = 120;
/// The library behind the native brain. TypeScript reports its Pi version.
const NATIVE_VERSION: &str = "rig 0.47.2";

/// `HarnessInfo`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HarnessInfo {
    pub id: &'static str,
    pub label: &'static str,
    pub built_in: bool,
    pub found: bool,
    pub path: Option<String>,
    pub version: Option<String>,
    pub login_hint: Option<&'static str>,
}

impl HarnessInfo {
    pub fn to_value(&self) -> Value {
        let mut out = json!({
            "id": self.id, "label": self.label, "builtIn": self.built_in, "found": self.found,
        });
        let optional = [
            ("path", self.path.as_deref()),
            ("version", self.version.as_deref()),
            ("loginHint", self.login_hint),
        ];
        for (key, value) in optional {
            if let Some(value) = value {
                out[key] = json!(value);
            }
        }
        out
    }
}

/// The first non-empty line of `<bin> --version`: never inference, it exits in
/// milliseconds and costs nothing. Windows `.cmd`/`.bat` shims need a shell,
/// so they report no version rather than going through one.
///
/// The probe gets a harness launch's PATH: a Dock or launchd PATH lacks the
/// binary's own directory, where an `#!/usr/bin/env node` CLI's node lives.
fn probe_version(path: &str, env: BTreeMap<String, String>) -> Option<String> {
    let lower = path.to_ascii_lowercase();
    if lower.ends_with(".cmd") || lower.ends_with(".bat") {
        return None;
    }
    let env = with_command_dir_on_path(path, env);
    let env = with_windows_login_path(
        env.into_iter().collect(),
        &WindowsLoginPathOptions::default(),
    );
    let output = version_output(path, Some(&env.into_iter().collect()), VERSION_TIMEOUT)?;
    let line = output.lines().map(js::trim).find(|l| !l.is_empty())?;
    let units: Vec<u16> = line.encode_utf16().take(MAX_VERSION_CHARS).collect();
    Some(String::from_utf16_lossy(&units))
}

/// The built-in native brain, always first, then each host CLI and whether
/// `resolve` found it. The version probes run side by side.
fn detect_with(
    resolve: impl Fn(&str) -> Option<String>,
    version: impl Fn(&str) -> Option<String> + Sync,
) -> Vec<HarnessInfo> {
    let paths = HOST_HARNESSES.map(|(id, _, _)| resolve(id));
    let version = &version;
    let versions = std::thread::scope(|scope| {
        let probes = paths
            .each_ref()
            .map(|path| path.as_deref().map(|p| scope.spawn(move || version(p))));
        probes.map(|probe| probe.and_then(|p| p.join().ok().flatten()))
    });
    let native = HarnessInfo {
        id: "native",
        label: "Built-in (native)",
        built_in: true,
        found: true,
        path: None,
        version: Some(NATIVE_VERSION.into()),
        login_hint: None,
    };
    let hosts = HOST_HARNESSES.into_iter().zip(paths).zip(versions).map(
        |(((id, label, login_hint), path), version)| HarnessInfo {
            id,
            label,
            built_in: false,
            found: path.is_some(),
            path,
            version,
            login_hint: Some(login_hint),
        },
    );
    std::iter::once(native).chain(hosts).collect()
}

/// `engine.harnesses.detect()` for the loaded config.
pub fn detect_harnesses(config: &Config) -> Vec<HarnessInfo> {
    let path_env = std::env::var("PATH").unwrap_or_default();
    detect_with(
        |id| resolve_harness_availability(config, id, &path_env)?.resolved,
        |path| {
            let env = std::env::vars_os()
                .filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?)))
                .collect();
            probe_version(path, env)
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_native_brain_is_first_and_names_the_locked_library() {
        let list = detect_with(|_| None, |_| panic!("nothing was found, so nothing runs"));
        let ids: Vec<_> = list.iter().map(|h| h.id).collect();
        assert_eq!(ids, ["native", "claude", "codex", "pi-host"]);
        let lock = include_str!("../../Cargo.lock").replace('\r', "");
        let (_, version) = NATIVE_VERSION.split_once(' ').unwrap();
        assert!(lock.contains(&format!("name = \"rig-core\"\nversion = \"{version}\"\n")));
        assert_eq!(
            list[0].to_value(),
            json!({"id": "native", "label": "Built-in (native)", "builtIn": true,
                "found": true, "version": NATIVE_VERSION})
        );
        assert_eq!(
            list[1].to_value(),
            json!({"id": "claude", "label": "Claude Code", "builtIn": false,
                "found": false, "loginHint": "claude auth login"})
        );
    }

    #[test]
    fn a_found_cli_reports_its_path_and_the_version_it_gave() {
        let list = detect_with(
            |id| (id != "codex").then(|| format!("/bin/{id}")),
            |path| {
                path.ends_with("claude")
                    .then(|| "2.1.0 (Claude Code)".into())
            },
        );
        assert_eq!(
            list[1].to_value(),
            json!({"id": "claude", "label": "Claude Code", "builtIn": false, "found": true,
                "path": "/bin/claude", "version": "2.1.0 (Claude Code)",
                "loginHint": "claude auth login"})
        );
        assert!(!list[2].found);
        assert_eq!(list[3].path.as_deref(), Some("/bin/pi-host"));
        assert_eq!(list[3].version, None);
    }

    #[test]
    fn a_windows_shim_reports_no_version() {
        for shim in [r"C:\npm\codex.cmd", r"C:\npm\codex.BAT"] {
            assert_eq!(probe_version(shim, BTreeMap::new()), None);
        }
    }

    #[cfg(unix)]
    #[test]
    fn an_env_node_cli_finds_the_node_beside_it_on_a_narrow_path() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let write = |name: &str, body: &str| {
            let path = dir.path().join(name);
            std::fs::write(&path, body).unwrap();
            std::fs::set_permissions(&path, PermissionsExt::from_mode(0o755)).unwrap();
            path.to_string_lossy().into_owned()
        };
        write("node", "#!/bin/sh\nprintf '\\n  pi 1.8.0  \\nmore\\n'\n");
        let pi = write("pi", "#!/usr/bin/env node\n");
        let narrow = BTreeMap::from([("PATH".to_string(), "/nonexistent".to_string())]);
        assert_eq!(probe_version(&pi, narrow).as_deref(), Some("pi 1.8.0"));

        let failing = write("claude", "#!/bin/sh\necho 1.0\nexit 3\n");
        assert_eq!(probe_version(&failing, BTreeMap::new()), None);
    }
}
