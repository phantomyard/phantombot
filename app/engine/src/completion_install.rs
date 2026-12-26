//! Zero-touch installation of shell tab-completion into the user's shells
//! (src/lib/completionInstall.ts, R7).
//!
//! `phantombot install` and `phantombot update` call
//! [`install_completions`] so completion "just works" after either, with no
//! extra command to run and no separate opt-in. `phantombot uninstall` calls
//! [`uninstall_completions`] to undo it cleanly.
//!
//! Strategy per shell — chosen so it works WITHOUT depending on the
//! bash-completion package being present or `$fpath` being pre-configured, and
//! without spawning a subprocess on every shell startup:
//!
//!   bash / zsh  The stub script (completionScript) is written under
//!               ~/.config/phantombot/completions/, and a small guarded block
//!               is appended to ~/.bashrc / ~/.zshrc that sources it. The block
//!               is delimited by BEGIN/END markers so it is idempotent (re-run
//!               replaces it) and removable on uninstall.
//!   fish        The stub is written straight to
//!               ~/.config/fish/completions/phantombot.fish, which fish
//!               auto-loads — no rc edit needed.
//!
//! On every `<TAB>` the stub still calls the dynamic `phantombot _complete`
//! backend, so the completion never drifts from the real command surface.
//!
//! POSIX only. On Windows this is a no-op (PowerShell completion is a separate
//! mechanism); callers get an empty result and print nothing.
//!
//! TypeScript's `out` sink is the caller's: every line it would write is
//! returned in [`InstallOutcome::messages`] for the caller to print.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use crate::completion::{completion_script, CompletionShell};
use crate::paths;
use crate::turn::cooldown_persist::write_file_atomic;

const BLOCK_BEGIN: &str = "# >>> phantombot completion >>>";
const BLOCK_END: &str = "# <<< phantombot completion <<<";

/// `CompletionInstallOptions`: every input the module reads can be overridden
/// so tests never touch the developer's real ~/.bashrc / ~/.zshrc / fish config.
#[derive(Clone, Debug, Default)]
pub struct CompletionInstallOptions {
    /// Home directory. Defaults to `os.homedir()`. Tests override.
    pub home: Option<PathBuf>,
    /// XDG config home. Defaults to `xdgConfigHome()`. Tests override.
    pub config_home: Option<PathBuf>,
    /// The user's login shell path ($SHELL). Defaults to `process.env.SHELL`.
    pub shell: Option<String>,
    /// Host platform (`"linux"`, `"darwin"`, `"win32"`). Defaults to this host.
    pub platform: Option<String>,
    /// `$ZDOTDIR` override for tests; the env var is read when unset.
    pub zdotdir: Option<PathBuf>,
}

/// The host platform as Node names it (`process.platform`).
pub fn host_platform() -> &'static str {
    match std::env::consts::OS {
        "macos" => "darwin",
        "windows" => "win32",
        other => other,
    }
}

/// Absolute paths this module reads and writes, resolved from the options.
struct Paths {
    bashrc: PathBuf,
    zshrc: PathBuf,
    bash_stub: PathBuf,
    zsh_stub: PathBuf,
    fish_completion: PathBuf,
}

fn resolve_paths(opts: &CompletionInstallOptions) -> Paths {
    let home = opts.home.clone().unwrap_or_else(paths::home);
    let config_home = opts
        .config_home
        .clone()
        .unwrap_or_else(paths::xdg_config_home);
    let stub_dir = config_home.join("phantombot").join("completions");
    let zshrc_home = match opts
        .zdotdir
        .clone()
        .or_else(|| std::env::var("ZDOTDIR").ok().map(PathBuf::from))
    {
        Some(dir) if !dir.as_os_str().is_empty() => dir,
        _ => home.clone(),
    };
    Paths {
        bashrc: home.join(".bashrc"),
        zshrc: zshrc_home.join(".zshrc"),
        bash_stub: stub_dir.join("phantombot.bash"),
        zsh_stub: stub_dir.join("phantombot.zsh"),
        fish_completion: config_home
            .join("fish")
            .join("completions")
            .join("phantombot.fish"),
    }
}

fn path_exists(p: &Path) -> bool {
    fs::metadata(p).is_ok()
}

fn read_or_empty(p: &Path) -> String {
    fs::read_to_string(p).unwrap_or_default()
}

/// Insert or replace the phantombot block in an rc file's text. Idempotent: a
/// second call with the same body is a no-op; a changed body replaces the old
/// block in place. Returns the new file text.
pub fn upsert_block(existing: &str, body: &str) -> String {
    let block = format!("{BLOCK_BEGIN}\n{body}\n{BLOCK_END}");
    let begin = existing.find(BLOCK_BEGIN);
    let end = existing.find(BLOCK_END);
    if let (Some(b), Some(e)) = (begin, end) {
        if e > b {
            let before = &existing[..b];
            let after = &existing[e + BLOCK_END.len()..];
            return format!("{before}{block}{after}");
        }
    }
    let sep = if existing.is_empty() || existing.ends_with('\n') {
        ""
    } else {
        "\n"
    };
    let lead = if existing.is_empty() { "" } else { "\n" };
    format!("{existing}{sep}{lead}{block}\n")
}

/// Remove the phantombot block from an rc file's text. Returns the new text.
pub fn remove_block(existing: &str) -> String {
    let begin = existing.find(BLOCK_BEGIN);
    let end = existing.find(BLOCK_END);
    let (Some(b), Some(e)) = (begin, end) else {
        return existing.to_string();
    };
    if e < b {
        return existing.to_string();
    }
    let mut after = &existing[e + BLOCK_END.len()..];
    if let Some(rest) = after.strip_prefix('\n') {
        after = rest;
    }
    let mut before = &existing[..b];
    // Also drop the blank line we inserted before the block, if present.
    if before.ends_with("\n\n") {
        before = &before[..before.len() - 1];
    }
    format!("{before}{after}")
}

fn bash_source_body(stub: &Path) -> String {
    let stub = stub.display();
    format!("[ -f \"{stub}\" ] && . \"{stub}\"")
}

fn zsh_source_body(stub: &Path) -> String {
    // compinit must run before the stub's `compdef` call; do it defensively
    // (a second compinit is cheap and harmless) so completion works even when
    // the user's .zshrc never sets up the completion system itself.
    let stub = stub.display();
    format!(
        "if [ -f \"{stub}\" ]; then\n  autoload -Uz compinit && compinit -u 2>/dev/null\n  source \"{stub}\"\nfi"
    )
}

/// Decide which shells to set up: any shell whose rc/config already exists, plus
/// the user's current login shell (so a fresh box still gets its own shell wired
/// up even before that rc file exists).
fn target_shells(paths: &Paths, config_home: &Path, login_shell: &str) -> Vec<CompletionShell> {
    let current = Path::new(login_shell)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let mut shells = Vec::new();
    if path_exists(&paths.bashrc) || current == "bash" {
        shells.push(CompletionShell::Bash);
    }
    if path_exists(&paths.zshrc) || current == "zsh" {
        shells.push(CompletionShell::Zsh);
    }
    if path_exists(&config_home.join("fish")) || current == "fish" {
        shells.push(CompletionShell::Fish);
    }
    shells
}

/// What [`install_completions`] reports: the shells wired up, and the lines
/// TypeScript would have written to its `out` sink.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct InstallOutcome {
    pub installed: Vec<CompletionShell>,
    pub messages: Vec<String>,
}

/// Install shell completion for the user's shells. Best-effort per shell: a
/// failure on one shell is reported but never throws.
pub fn install_completions(opts: &CompletionInstallOptions) -> InstallOutcome {
    let platform = opts
        .platform
        .clone()
        .unwrap_or_else(|| host_platform().to_string());
    if platform != "linux" && platform != "darwin" {
        return InstallOutcome::default();
    }

    let config_home = opts
        .config_home
        .clone()
        .unwrap_or_else(paths::xdg_config_home);
    let paths = resolve_paths(opts);
    let login_shell = opts
        .shell
        .clone()
        .or_else(|| std::env::var("SHELL").ok())
        .unwrap_or_default();
    let shells = target_shells(&paths, &config_home, &login_shell);

    let mut outcome = InstallOutcome::default();
    for shell in shells {
        let res: io::Result<()> = match shell {
            CompletionShell::Bash => {
                write_file_atomic(&paths.bash_stub, &completion_script(shell, "phantombot"))
                    .and_then(|_| {
                        let next = upsert_block(
                            &read_or_empty(&paths.bashrc),
                            &bash_source_body(&paths.bash_stub),
                        );
                        write_file_atomic(&paths.bashrc, &next)
                    })
            }
            CompletionShell::Zsh => {
                write_file_atomic(&paths.zsh_stub, &completion_script(shell, "phantombot"))
                    .and_then(|_| {
                        let next = upsert_block(
                            &read_or_empty(&paths.zshrc),
                            &zsh_source_body(&paths.zsh_stub),
                        );
                        write_file_atomic(&paths.zshrc, &next)
                    })
            }
            CompletionShell::Fish => write_file_atomic(
                &paths.fish_completion,
                &completion_script(shell, "phantombot"),
            ),
        };
        match res {
            Ok(()) => outcome.installed.push(shell),
            Err(e) => outcome.messages.push(format!(
                "warning: could not install {} completion: {e}\n",
                shell.as_str()
            )),
        }
    }

    if !outcome.installed.is_empty() {
        let names: Vec<&str> = outcome.installed.iter().map(|s| s.as_str()).collect();
        outcome.messages.push(format!(
            "installed shell completion: {} (open a new shell to activate)\n",
            names.join(", ")
        ));
    }
    outcome
}

/// Remove everything [`install_completions`] wrote: the stub files, the fish
/// completion, and the guarded blocks from the rc files. Best-effort; never
/// throws.
pub fn uninstall_completions(opts: &CompletionInstallOptions) {
    let platform = opts
        .platform
        .clone()
        .unwrap_or_else(|| host_platform().to_string());
    if platform != "linux" && platform != "darwin" {
        return;
    }

    let paths = resolve_paths(opts);

    for stub in [&paths.bash_stub, &paths.zsh_stub, &paths.fish_completion] {
        let _ = fs::remove_file(stub);
    }

    for rc in [&paths.bashrc, &paths.zshrc] {
        if let Ok(existing) = fs::read_to_string(rc) {
            let next = remove_block(&existing);
            if next != existing {
                let _ = write_file_atomic(rc, &next);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fixture {
        _home: tempfile::TempDir,
        _cfg: tempfile::TempDir,
        home: PathBuf,
        config_home: PathBuf,
    }

    fn fixture() -> Fixture {
        let home = tempfile::tempdir().unwrap();
        let cfg = tempfile::tempdir().unwrap();
        let home_path = home.path().to_path_buf();
        let cfg_path = cfg.path().to_path_buf();
        Fixture {
            _home: home,
            _cfg: cfg,
            home: home_path,
            config_home: cfg_path,
        }
    }

    fn opts(f: &Fixture, shell: &str) -> CompletionInstallOptions {
        CompletionInstallOptions {
            home: Some(f.home.clone()),
            config_home: Some(f.config_home.clone()),
            shell: Some(shell.to_string()),
            platform: Some("linux".to_string()),
            zdotdir: Some(f.home.clone()),
        }
    }

    #[test]
    fn appends_a_delimited_block_to_empty_content() {
        let body = r#"source "/x/y.bash""#;
        let out = upsert_block("", body);
        assert!(out.contains("# >>> phantombot completion >>>"));
        assert!(out.contains(body));
        assert!(out.contains("# <<< phantombot completion <<<"));
        assert_eq!(
            out,
            "# >>> phantombot completion >>>\nsource \"/x/y.bash\"\n# <<< phantombot completion <<<\n"
        );
    }

    #[test]
    fn preserves_existing_content_and_separates_with_a_blank_line() {
        let out = upsert_block("export FOO=1", r#"source "/x/y.bash""#);
        assert!(out.starts_with("export FOO=1\n\n# >>> phantombot"));
    }

    #[test]
    fn is_idempotent_and_re_inserting_the_same_body_does_not_stack_blocks() {
        let body = r#"source "/x/y.bash""#;
        let once = upsert_block("export FOO=1", body);
        let twice = upsert_block(&once, body);
        assert_eq!(twice, once);
        assert_eq!(twice.matches("phantombot completion >>>").count(), 1);
    }

    #[test]
    fn replaces_a_changed_body_in_place() {
        let first = upsert_block("keep=me", r#"source "/old""#);
        let second = upsert_block(&first, r#"source "/new""#);
        assert!(second.contains("keep=me"));
        assert!(second.contains(r#"source "/new""#));
        assert!(!second.contains(r#"source "/old""#));
        assert_eq!(second.matches("phantombot completion >>>").count(), 1);
    }

    #[test]
    fn remove_block_strips_the_block_and_its_leading_blank_line() {
        let with_block = upsert_block("export FOO=1", r#"source "/x/y.bash""#);
        assert_eq!(remove_block(&with_block), "export FOO=1\n");
    }

    #[test]
    fn remove_block_is_a_no_op_when_no_block_is_present() {
        assert_eq!(remove_block("export FOO=1\n"), "export FOO=1\n");
    }

    #[test]
    fn bash_writes_a_stub_and_sources_it_from_bashrc() {
        let f = fixture();
        fs::write(f.home.join(".bashrc"), "export EXISTING=1\n").unwrap();

        let out = install_completions(&opts(&f, "/bin/bash"));
        assert_eq!(out.installed, vec![CompletionShell::Bash]);

        let stub = fs::read_to_string(
            f.config_home
                .join("phantombot")
                .join("completions")
                .join("phantombot.bash"),
        )
        .unwrap();
        assert!(stub.contains("complete -F _phantombot_complete phantombot"));

        let rc = fs::read_to_string(f.home.join(".bashrc")).unwrap();
        assert!(rc.contains("export EXISTING=1"));
        assert!(rc.contains("# >>> phantombot completion >>>"));
        assert!(rc.contains("/phantombot/completions/phantombot.bash\""));
        assert_eq!(
            out.messages,
            vec!["installed shell completion: bash (open a new shell to activate)\n".to_string()]
        );
    }

    #[test]
    fn zsh_sources_the_stub_and_runs_compinit_before_it() {
        let f = fixture();
        fs::write(f.home.join(".zshrc"), "# my zshrc\n").unwrap();

        let out = install_completions(&opts(&f, "/usr/bin/zsh"));
        assert_eq!(out.installed, vec![CompletionShell::Zsh]);

        let rc = fs::read_to_string(f.home.join(".zshrc")).unwrap();
        assert!(rc.contains("compinit"));
        assert!(rc.contains("/phantombot/completions/phantombot.zsh\""));
        let compinit_at = rc.find("compinit").unwrap();
        let source_at = rc.find("source \"").unwrap();
        assert!(compinit_at < source_at);
    }

    #[test]
    fn fish_drops_an_auto_loaded_completion_file_with_no_rc_edit() {
        let f = fixture();
        fs::create_dir_all(f.config_home.join("fish")).unwrap();

        let out = install_completions(&opts(&f, "/usr/bin/fish"));
        assert_eq!(out.installed, vec![CompletionShell::Fish]);

        let fish_file = fs::read_to_string(
            f.config_home
                .join("fish")
                .join("completions")
                .join("phantombot.fish"),
        )
        .unwrap();
        assert!(fish_file.contains("complete -c phantombot -f"));
        assert!(!f.home.join(".bashrc").exists());
    }

    #[test]
    fn targets_a_shell_purely_because_its_rc_file_already_exists() {
        let f = fixture();
        fs::write(f.home.join(".bashrc"), "").unwrap();
        fs::write(f.home.join(".zshrc"), "").unwrap();

        let out = install_completions(&opts(&f, "/bin/bash"));
        assert_eq!(
            out.installed,
            vec![CompletionShell::Bash, CompletionShell::Zsh]
        );
    }

    #[test]
    fn is_idempotent_across_repeated_installs() {
        let f = fixture();
        fs::write(f.home.join(".bashrc"), "export EXISTING=1\n").unwrap();
        install_completions(&opts(&f, "/bin/bash"));
        install_completions(&opts(&f, "/bin/bash"));
        let rc = fs::read_to_string(f.home.join(".bashrc")).unwrap();
        assert_eq!(rc.matches("phantombot completion >>>").count(), 1);
    }

    #[test]
    fn windows_is_a_no_op() {
        let f = fixture();
        let mut o = opts(&f, "pwsh");
        o.platform = Some("win32".to_string());
        let out = install_completions(&o);
        assert!(out.installed.is_empty());
        assert!(out.messages.is_empty());
        assert!(!f.config_home.join("phantombot").exists());
    }

    #[test]
    fn uninstall_removes_the_stub_the_fish_file_and_the_rc_block() {
        let f = fixture();
        fs::write(f.home.join(".bashrc"), "export EXISTING=1\n").unwrap();
        fs::create_dir_all(f.config_home.join("fish")).unwrap();
        install_completions(&opts(&f, "/bin/bash"));

        uninstall_completions(&CompletionInstallOptions {
            home: Some(f.home.clone()),
            config_home: Some(f.config_home.clone()),
            shell: None,
            platform: Some("linux".to_string()),
            zdotdir: Some(f.home.clone()),
        });

        let rc = fs::read_to_string(f.home.join(".bashrc")).unwrap();
        assert_eq!(rc, "export EXISTING=1\n");
        assert!(!rc.contains("phantombot completion"));
        assert!(!f
            .config_home
            .join("phantombot")
            .join("completions")
            .join("phantombot.bash")
            .exists());
    }

    #[test]
    fn host_platform_uses_node_names() {
        let p = host_platform();
        assert!(matches!(
            p,
            "linux" | "darwin" | "win32" | "freebsd" | "android"
        ));
    }
}
