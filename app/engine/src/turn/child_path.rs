//! The PATH a harness child gets (src/lib/processGroup.ts: `prependToPath`,
//! `withCommandDirOnPath`, `withPhantombotBinDirOnPath`,
//! `recordHarnessBinDirs`, `withHarnessBinDirsOnPath`, `harnessChildEnv`).
//!
//! A daemon started by systemd, launchd or a Scheduled Task has a narrow PATH.
//! Phantombot finds each harness by absolute path and can start it anyway, but
//! the child still needs three folders it may not have: the harness's own (its
//! `#!/usr/bin/env node` interpreter sits there), phantombot's (the agent's
//! shell calls back into the CLI) and the sibling harnesses'.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Mutex, PoisonError};

use crate::windows_path::{
    current_platform, normalize_path_key, path_key_of, with_windows_login_path, Env,
    WindowsLoginPathOptions,
};

/// Folders of every harness binary resolved so far, in the order found.
/// Process-wide, like the TS set.
static HARNESS_BIN_DIRS: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// `recordHarnessBinDirs`: remember the folders of resolved harness binaries so
/// every later harness child has them on PATH.
pub fn record_harness_bin_dirs<'a>(bins: impl IntoIterator<Item = &'a String>) {
    let mut dirs = HARNESS_BIN_DIRS
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    add_bin_dirs(&mut dirs, bins);
}

fn add_bin_dirs<'a>(dirs: &mut Vec<String>, bins: impl IntoIterator<Item = &'a String>) {
    for dir in bins.into_iter().filter_map(|bin| absolute_dir(bin)) {
        if !dirs.contains(&dir) {
            dirs.push(dir);
        }
    }
}

/// The folder of an ABSOLUTE binary. A bare name has none: its `dirname` is
/// `.`, which must never reach PATH.
fn absolute_dir(bin: &str) -> Option<String> {
    let path = Path::new(bin);
    if !path.is_absolute() {
        return None;
    }
    Some(path.parent()?.to_string_lossy().into_owned())
}

/// `prependToPath`: put `dirs` ahead of PATH, skipping any already there, under
/// the key that really holds PATH (Windows spells it `Path`).
fn prepend_to_path(env: Env, dirs: &[String], platform: &str) -> Env {
    let mut env = normalize_path_key(env, platform);
    let key = path_key_of(&env, platform);
    let sep = if platform == "win32" { ";" } else { ":" };
    let current = env
        .iter()
        .find(|(k, _)| *k == key)
        .map(|(_, v)| v.clone())
        .unwrap_or_default();
    let mut next: Vec<&str> = dirs
        .iter()
        .map(String::as_str)
        .filter(|dir| !current.split(sep).any(|entry| entry == *dir))
        .collect();
    if next.is_empty() {
        return env;
    }
    if !current.is_empty() {
        next.push(&current);
    }
    let next = next.join(sep);
    match env.iter_mut().find(|(k, _)| *k == key) {
        Some((_, value)) => *value = next,
        None => env.push((key, next)),
    }
    env
}

/// `harnessChildEnv`: the env a harness child is started with. On Windows it
/// also gets the full machine and user PATH of a fresh login.
pub fn harness_child_env(bin: &str, env: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    let recorded = HARNESS_BIN_DIRS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    let exe = std::env::current_exe()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    let env = env.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
    let env = child_env_with(bin, env, &exe, &recorded, current_platform());
    with_windows_login_path(env, &WindowsLoginPathOptions::default())
        .into_iter()
        .collect()
}

fn child_env_with(bin: &str, env: Env, exe: &str, recorded: &[String], platform: &str) -> Env {
    let own = absolute_dir(bin);
    // Only the installed binary: a dev build's folder has no `phantombot` in it.
    let phantombot =
        absolute_dir(exe).filter(|_| crate::binary_identity::is_phantombot_binary(exe));
    let env = prepend_to_path(env, own.as_slice(), platform);
    let env = prepend_to_path(env, phantombot.as_slice(), platform);
    prepend_to_path(env, recorded, platform)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    const DEV: &str = "/work/target/debug/phantomyard-native";
    const EXE: &str = "/opt/phantombot/phantombot";

    fn path(bin: &str, before: Option<&str>, exe: &str, recorded: &[&str]) -> Option<String> {
        let env = before.map(|p| ("PATH".into(), p.into())).into_iter();
        let mut dirs = Vec::new();
        let bins: Vec<String> = recorded.iter().map(|b| b.to_string()).collect();
        add_bin_dirs(&mut dirs, &bins);
        child_env_with(bin, env.collect(), exe, &dirs, "linux")
            .into_iter()
            .find(|(k, _)| k == "PATH")
            .map(|(_, v)| v)
    }

    fn some(s: &str) -> Option<String> {
        Some(s.into())
    }

    #[test]
    fn an_absolute_harness_puts_its_own_folder_first() {
        let pi = "/opt/node/bin/pi";
        assert_eq!(
            path(pi, Some("/usr/bin:/bin"), DEV, &[]),
            some("/opt/node/bin:/usr/bin:/bin")
        );
        assert_eq!(
            path(pi, Some("/usr/bin:/opt/node/bin"), DEV, &[]),
            some("/usr/bin:/opt/node/bin")
        );
        assert_eq!(path(pi, None, DEV, &[]), some("/opt/node/bin"));
        assert_eq!(path(pi, Some(""), DEV, &[]), some("/opt/node/bin"));
    }

    #[test]
    fn a_bare_name_adds_nothing() {
        assert_eq!(
            path("pi", Some("/usr/bin"), DEV, &["codex", "./local/pi"]),
            some("/usr/bin")
        );
        assert_eq!(path("pi", None, DEV, &[]), None);
    }

    #[test]
    fn the_installed_binary_adds_its_folder_and_a_dev_build_does_not() {
        assert_eq!(
            path("pi", Some("/usr/bin"), EXE, &[]),
            some("/opt/phantombot:/usr/bin")
        );
        assert_eq!(
            path("pi", Some("/opt/phantombot:/usr/bin"), EXE, &[]),
            some("/opt/phantombot:/usr/bin")
        );
        assert_eq!(path("pi", None, EXE, &[]), some("/opt/phantombot"));
        assert_eq!(
            path(
                "pi",
                Some("/usr/bin"),
                "/work/target/release/phantomyard-ai",
                &[]
            ),
            some("/usr/bin")
        );
    }

    #[test]
    fn sibling_harness_folders_are_added_once_and_in_typescript_order() {
        let siblings = [
            "/u/.bun/bin/pi",
            "/u/.bun/bin/claude",
            "/opt/codex/bin/codex",
        ];
        assert_eq!(
            path("/u/.bun/bin/pi", Some("/usr/bin"), EXE, &siblings),
            some("/opt/codex/bin:/opt/phantombot:/u/.bun/bin:/usr/bin")
        );
    }

    #[test]
    fn windows_writes_back_to_the_key_that_holds_path() {
        let env = vec![("Path".to_string(), "C:\\Windows".to_string())];
        assert_eq!(
            prepend_to_path(env, &["C:\\pi".to_string()], "win32"),
            [("Path".to_string(), "C:\\pi;C:\\Windows".to_string())]
        );
    }

    /// The systemd failure this exists for: the interpreter is only beside the
    /// script, and the daemon's PATH does not include that folder.
    #[test]
    fn a_real_child_finds_the_interpreter_beside_its_script() {
        use crate::turn::runner::HarnessProcess;
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("pi");
        std::os::unix::fs::symlink("/bin/sh", dir.path().join("fake-node")).unwrap();
        std::fs::write(&bin, "#!/usr/bin/env fake-node\nprintf ran\n").unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        let env = BTreeMap::from([("PATH".to_string(), "/usr/bin:/bin".to_string())]);
        let argv = [bin.display().to_string()];
        let child = crate::turn::proc::spawn_in_new_session(&argv, None, &env).unwrap();
        let mut out = [0u8; 16];
        let n = child.read_stdout(&mut out).unwrap();
        assert_eq!(&out[..n], b"ran");
    }
}
