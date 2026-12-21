//! Detection of the installs `phantombot migrate` replaces and of the new
//! `phantomyard-ai` binary (S-last b, app/PLAN.md).
//!
//! Everything here is READ-ONLY: it answers "what is on this host" so the
//! migration can decide whether there is anything to do and what it is about
//! to touch. Nothing in this module creates, copies, moves or deletes a file.
//!
//! The new binary keeps phantombot's on-disk layout, byte for byte — same
//! `~/.config/phantombot`, `~/.local/share/phantombot`, `~/.local/state/phantombot`
//! on every platform (see `src/config.ts` XDG base-directory resolution) — so
//! persona stores, vaults, `memory.sqlite`, tasks and chat keys need no copy
//! at all. What a migration DOES have to deal with is:
//!
//!   - the old `phantombot` program in the install dir, which `ensure_alias`
//!     (migrate/alias.rs) reports as a foreign program and never overwrites;
//!   - a PhantomChat Electron profile under `~/.config/phantomchat`, whose
//!     `safeStorage` API keys only Electron can decrypt (the hand-over reads
//!     them and the profile is removed only after recovery is proven);
//!   - whether the new `phantomyard-ai` binary is already installed and
//!     whether the `phantombot` path is already its alias.

use std::path::{Path, PathBuf};

use crate::paths;

/// Config/data/state directory name — shared by the old and the new binary.
pub const APP_DIR: &str = "phantombot";

/// PhantomChat Electron's `app.getPath("userData")` directory name.
pub const PHANTOMCHAT_DIR: &str = "phantomchat";

/// The new desktop app's Tauri bundle identifier (`app/src-tauri/tauri.conf.json`).
/// Tauri's `app.path().app_data_dir()` is the platform app-data dir plus this
/// identifier, and the desktop engine root is `<app_data_dir>/phantombot`
/// (`app/src-tauri/src/lib.rs`) with the Electron layout — `config/`, `data/`,
/// `state/`: personas, `identity.json`, vaults, `memory.sqlite`, tasks.
pub const DESKTOP_APP_IDENTIFIER: &str = "ai.phantomyard.desktop";

/// The old program's file name in the install dir.
pub const OLD_BINARY_NAME: &str = if cfg!(windows) {
    "phantombot.exe"
} else {
    "phantombot"
};

/// The new single binary's file name in the install dir.
pub const NEW_BINARY_NAME: &str = if cfg!(windows) {
    "phantomyard-ai.exe"
} else {
    "phantomyard-ai"
};

/// The filesystem roots a detection reads. Built from the environment in
/// production ([`Roots::from_env`]) and from a temp dir in tests
/// ([`Roots::under`]) so no test ever looks at the real home.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Roots {
    pub home: PathBuf,
    pub config_home: PathBuf,
    pub data_home: PathBuf,
    pub state_home: PathBuf,
    /// Where the OLD `phantombot` program lives (`PHANTOMBOT_INSTALL_DIR` when
    /// set, else `~/.local/bin` on unix and `%LOCALAPPDATA%\Programs\phantombot`
    /// on Windows — the folder install.sh / install.ps1 install into).
    pub old_install_dir: PathBuf,
    /// Where the NEW `phantomyard-ai` binary lives (`PHANTOMYARD_INSTALL_DIR`
    /// when set, else `~/.local/bin` on unix and `%LOCALAPPDATA%\Phantomyard Desktop`
    /// on Windows — the Tauri install dir, whose `bin\` holds the console
    /// launcher `phantomyard-ai.com`). The two dirs DIFFER on Windows: the old
    /// program is under `Programs\phantombot`, the app under its own folder.
    pub app_install_dir: PathBuf,
    /// Where the PhantomChat Electron program itself is installed — the
    /// desktop app that S-last c removes once its key hand-over is proven
    /// (`PHANTOMCHAT_INSTALL_DIR` when set, else each platform's install
    /// location). A directory is only treated as an install when it holds the
    /// app's executable (see `handover::phantomchat_installs`). An AppImage
    /// file the user put anywhere is not found here and is left alone.
    pub phantomchat_app_dirs: Vec<PathBuf>,
    /// The new desktop app's own data dir — Tauri's `app.path().app_data_dir()`:
    /// `$XDG_DATA_HOME/ai.phantomyard.desktop` on Linux,
    /// `~/Library/Application Support/ai.phantomyard.desktop` on macOS and
    /// `%APPDATA%\ai.phantomyard.desktop` on Windows. Its engine root is
    /// `<dir>/phantombot` ([`Roots::desktop_engine_root`]), where the Electron
    /// desktop persona store is relocated during the hand-over.
    pub desktop_app_data_dir: PathBuf,
}

impl Roots {
    /// Resolve the roots exactly as the installers do: `PHANTOMBOT_INSTALL_DIR`
    /// and `PHANTOMYARD_INSTALL_DIR` when set and non-empty, else each
    /// platform's install dirs; the XDG dirs through `paths` (so `XDG_*`
    /// overrides are honoured).
    pub fn from_env() -> Self {
        let home = paths::home();
        let old_install_dir =
            env_dir("PHANTOMBOT_INSTALL_DIR").unwrap_or_else(|| default_old_install_dir(&home));
        let app_install_dir =
            env_dir("PHANTOMYARD_INSTALL_DIR").unwrap_or_else(|| default_app_install_dir(&home));
        let phantomchat_app_dirs = env_dir("PHANTOMCHAT_INSTALL_DIR")
            .map(|d| vec![d])
            .unwrap_or_else(|| default_phantomchat_app_dirs(&home));
        let config_home = paths::xdg_config_home();
        let data_home = paths::xdg_data_home();
        Self {
            desktop_app_data_dir: desktop_app_data_for(&home, &data_home, os_name()),
            config_home,
            data_home,
            state_home: paths::xdg_state_home(),
            home,
            old_install_dir,
            app_install_dir,
            phantomchat_app_dirs,
        }
    }

    /// The layout a fresh host has under `home`, with no env overrides: on
    /// unix both binaries live in `~/.local/bin`.
    pub fn under(home: &Path) -> Self {
        let bin = home.join(".local").join("bin");
        let data_home = home.join(".local").join("share");
        Self {
            home: home.to_path_buf(),
            config_home: home.join(".config"),
            desktop_app_data_dir: data_home.join(DESKTOP_APP_IDENTIFIER),
            data_home,
            state_home: home.join(".local").join("state"),
            old_install_dir: bin.clone(),
            app_install_dir: bin,
            // The Linux deb/rpm install dir, mirrored under the fake home so
            // a test never looks at the real /opt.
            phantomchat_app_dirs: vec![home.join("opt").join(PHANTOMCHAT_APP_DIR)],
        }
    }

    pub fn old_binary_path(&self) -> PathBuf {
        paths::join(&self.old_install_dir, OLD_BINARY_NAME)
    }

    pub fn new_binary_path(&self) -> PathBuf {
        paths::join(&self.app_install_dir, NEW_BINARY_NAME)
    }

    pub fn app_config_dir(&self) -> PathBuf {
        paths::join(&self.config_home, APP_DIR)
    }

    pub fn app_data_dir(&self) -> PathBuf {
        paths::join(&self.data_home, APP_DIR)
    }

    pub fn app_state_dir(&self) -> PathBuf {
        paths::join(&self.state_home, APP_DIR)
    }

    /// The Electron app's `app.getPath("userData")` — per platform, because
    /// Electron's userData is NOT `~/.config` everywhere: on Windows it is
    /// `%APPDATA%\phantomchat` and on macOS `~/Library/Application Support/phantomchat`.
    pub fn phantomchat_user_data_dir(&self) -> PathBuf {
        phantomchat_user_data_for(&self.home, &self.config_home, os_name())
    }

    /// The new desktop app's engine root — `<app_data_dir>/phantombot`
    /// (`app/src-tauri/src/lib.rs`), the same `config/`, `data/`, `state/`
    /// layout the Electron app kept in `<userData>/phantombot`.
    pub fn desktop_engine_root(&self) -> PathBuf {
        paths::join(&self.desktop_app_data_dir, APP_DIR)
    }
}

/// The operating-system family this build targets, as a value so the
/// per-platform path rules below can be tested for every platform on one host.
fn os_name() -> &'static str {
    if cfg!(windows) {
        "windows"
    } else if cfg!(target_os = "macos") {
        "macos"
    } else {
        "linux"
    }
}

/// Windows `%APPDATA%` (roaming), the base both Electron userData and the
/// Tauri app data dir use there.
fn roaming_app_data(home: &Path) -> PathBuf {
    env_dir("APPDATA").unwrap_or_else(|| home.join("AppData").join("Roaming"))
}

/// Electron `app.getPath("userData")` for PhantomChat on `os`.
fn phantomchat_user_data_for(home: &Path, config_home: &Path, os: &str) -> PathBuf {
    match os {
        "windows" => roaming_app_data(home).join(PHANTOMCHAT_DIR),
        "macos" => home
            .join("Library")
            .join("Application Support")
            .join(PHANTOMCHAT_DIR),
        _ => paths::join(config_home, PHANTOMCHAT_DIR),
    }
}

/// Tauri `app.path().app_data_dir()` for `ai.phantomyard.desktop` on `os`.
fn desktop_app_data_for(home: &Path, data_home: &Path, os: &str) -> PathBuf {
    match os {
        "windows" => roaming_app_data(home).join(DESKTOP_APP_IDENTIFIER),
        "macos" => home
            .join("Library")
            .join("Application Support")
            .join(DESKTOP_APP_IDENTIFIER),
        _ => paths::join(data_home, DESKTOP_APP_IDENTIFIER),
    }
}

fn env_dir(name: &str) -> Option<PathBuf> {
    match std::env::var_os(name) {
        Some(v) if !v.is_empty() => Some(PathBuf::from(v)),
        _ => None,
    }
}

fn local_app_data(home: &Path) -> PathBuf {
    env_dir("LOCALAPPDATA").unwrap_or_else(|| home.join("AppData").join("Local"))
}

/// The old `phantombot` program's folder: install.sh puts it in
/// `~/.local/bin`; install.ps1 puts it in `%LOCALAPPDATA%\Programs\phantombot`.
fn default_old_install_dir(home: &Path) -> PathBuf {
    if cfg!(windows) {
        local_app_data(home).join("Programs").join("phantombot")
    } else {
        home.join(".local").join("bin")
    }
}

/// The new app's folder: `~/.local/bin` on unix (the single binary sits beside
/// the alias), `%LOCALAPPDATA%\Phantomyard Desktop` on Windows (the Tauri
/// per-user install dir, with the console launcher in its `bin\`).
fn default_app_install_dir(home: &Path) -> PathBuf {
    if cfg!(windows) {
        local_app_data(home).join("Phantomyard Desktop")
    } else {
        home.join(".local").join("bin")
    }
}

/// The PhantomChat Electron app's folder name (deb/rpm install into
/// `/opt/PhantomChat`; Windows NSIS into `%LOCALAPPDATA%\Programs\PhantomChat`).
pub const PHANTOMCHAT_APP_DIR: &str = "PhantomChat";

/// The PhantomChat Electron program's default install locations.
fn default_phantomchat_app_dirs(home: &Path) -> Vec<PathBuf> {
    if cfg!(windows) {
        vec![local_app_data(home)
            .join("Programs")
            .join(PHANTOMCHAT_APP_DIR)]
    } else if cfg!(target_os = "macos") {
        vec![
            PathBuf::from("/Applications").join("PhantomChat.app"),
            home.join("Applications").join("PhantomChat.app"),
        ]
    } else {
        vec![PathBuf::from("/opt").join(PHANTOMCHAT_APP_DIR)]
    }
}

/// What sits at the `phantombot` path in the install dir.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OldProgram {
    /// Nothing at the path.
    Missing,
    /// The alias already points at the new binary (nothing to do).
    IsAlias,
    /// A regular program file — the old phantombot install, or a foreign
    /// program. The migration backs it up and only removes it after proof.
    Program(PathBuf),
    /// A symlink that does not resolve to the new binary.
    ForeignLink(PathBuf),
}

/// The standalone phantombot store. Existence only; never opened for writing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PhantombotStore {
    pub config_dir: PathBuf,
    pub data_dir: PathBuf,
    pub state_dir: PathBuf,
    /// `config.toml` present.
    pub has_config: bool,
    /// `memory.sqlite` present in the data dir (the live memory DB).
    pub has_memory_db: bool,
    /// Names of persona directories under `<data>/personas/`, sorted.
    pub personas: Vec<String>,
}

impl PhantombotStore {
    /// True if any part of the store exists (a host that has run phantombot).
    pub fn present(&self) -> bool {
        self.has_config || self.has_memory_db || !self.personas.is_empty()
    }
}

/// The PhantomChat Electron profile (its `userData` dir).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PhantomChatProfile {
    pub user_data: PathBuf,
    /// The profile looks like an Electron app's (it has `Local State` or
    /// `Preferences` — those are what `safeStorage` and the app settings live
    /// in).
    pub electron_profile: bool,
}

impl PhantomChatProfile {
    pub fn present(&self) -> bool {
        self.electron_profile
    }
}

/// Everything the migration needs to know about this host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Inventory {
    pub roots: Roots,
    pub old_program: OldProgram,
    pub new_binary: Option<PathBuf>,
    pub store: PhantombotStore,
    pub phantomchat: PhantomChatProfile,
}

impl Inventory {
    /// The new binary is installed and runnable (exists and is a file).
    pub fn new_binary_present(&self) -> bool {
        self.new_binary.is_some()
    }

    /// There is an old program or Electron profile the migration has to deal
    /// with. A fresh host (nothing old) is never migrated.
    pub fn needs_migration(&self) -> bool {
        matches!(
            self.old_program,
            OldProgram::Program(_) | OldProgram::ForeignLink(_)
        ) || self.phantomchat.present()
    }

    /// One-line summary for the CLI / logs.
    pub fn summary(&self) -> String {
        let old = match &self.old_program {
            OldProgram::Missing => "no old phantombot binary".to_string(),
            OldProgram::IsAlias => "phantombot is already the alias".to_string(),
            OldProgram::Program(p) => format!("old phantombot at {}", p.display()),
            OldProgram::ForeignLink(p) => format!("phantombot is a symlink to {}", p.display()),
        };
        let chat = if self.phantomchat.present() {
            "PhantomChat profile present"
        } else {
            "no PhantomChat profile"
        };
        let personas = self.store.personas.len();
        let new = if self.new_binary_present() {
            "phantomyard-ai installed"
        } else {
            "phantomyard-ai NOT installed"
        };
        format!("{old}; {chat}; {new}; {personas} persona(s)")
    }
}

/// Inspect `roots` and return what is installed. Read-only.
pub fn detect(roots: &Roots) -> Inventory {
    let new_binary = roots
        .new_binary_path()
        .is_file()
        .then(|| roots.new_binary_path());

    let old_path = roots.old_binary_path();
    let old_program = match std::fs::symlink_metadata(&old_path) {
        Err(_) => OldProgram::Missing,
        Ok(meta) if meta.file_type().is_symlink() => {
            match std::fs::canonicalize(&old_path) {
                Ok(target) if target == canonical_or_self(&roots.new_binary_path()) => {
                    OldProgram::IsAlias
                }
                Ok(target) => OldProgram::ForeignLink(target),
                // A dangling link: the alias module repairs it; for detection
                // it is not a live old program.
                Err(_) => OldProgram::Missing,
            }
        }
        Ok(_) => OldProgram::Program(old_path),
    };

    let config_dir = roots.app_config_dir();
    let data_dir = roots.app_data_dir();
    let state_dir = roots.app_state_dir();
    let personas = list_personas(&data_dir.join("personas"));
    let store = PhantombotStore {
        has_config: config_dir.join("config.toml").is_file(),
        has_memory_db: data_dir.join("memory.sqlite").is_file(),
        personas,
        config_dir,
        data_dir,
        state_dir,
    };

    let user_data = roots.phantomchat_user_data_dir();
    let phantomchat = PhantomChatProfile {
        electron_profile: user_data.join("Local State").is_file()
            || user_data.join("Preferences").is_file(),
        user_data,
    };

    Inventory {
        roots: roots.clone(),
        old_program,
        new_binary,
        store,
        phantomchat,
    }
}

fn canonical_or_self(p: &Path) -> PathBuf {
    std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf())
}

fn list_personas(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = match std::fs::read_dir(dir) {
        Ok(rd) => rd
            .filter_map(|e| e.ok())
            .filter(|e| e.file_type().map(|t| t.is_dir()).unwrap_or(false))
            .filter_map(|e| e.file_name().to_str().map(str::to_string))
            .collect(),
        Err(_) => Vec::new(),
    };
    names.sort();
    names
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn temp_root(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "phm-detect-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn touch(p: &Path) {
        if let Some(parent) = p.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(p, b"x").unwrap();
    }

    #[test]
    fn fresh_host_needs_no_migration() {
        let home = temp_root("fresh");
        let roots = Roots::under(&home);
        let inv = detect(&roots);
        assert!(!inv.needs_migration());
        assert!(!inv.new_binary_present());
        assert_eq!(inv.old_program, OldProgram::Missing);
        assert!(inv.store.personas.is_empty());
        assert!(!inv.store.present());
        assert!(!inv.phantomchat.present());
        fs::remove_dir_all(&home).ok();
    }

    #[test]
    fn old_binary_and_store_are_detected() {
        let home = temp_root("old");
        let roots = Roots::under(&home);
        touch(&roots.old_binary_path());
        touch(&roots.app_config_dir().join("config.toml"));
        touch(&roots.app_data_dir().join("memory.sqlite"));
        fs::create_dir_all(roots.app_data_dir().join("personas").join("kai")).unwrap();
        fs::create_dir_all(roots.app_data_dir().join("personas").join("lena")).unwrap();
        let inv = detect(&roots);
        assert!(inv.needs_migration());
        assert_eq!(
            inv.old_program,
            OldProgram::Program(roots.old_binary_path())
        );
        assert!(inv.store.present());
        assert!(inv.store.has_config);
        assert!(inv.store.has_memory_db);
        assert_eq!(inv.store.personas, vec!["kai", "lena"]);
        fs::remove_dir_all(&home).ok();
    }

    #[test]
    fn alias_already_pointing_at_new_binary_is_not_an_old_program() {
        let home = temp_root("alias");
        let roots = Roots::under(&home);
        touch(&roots.new_binary_path());
        fs::create_dir_all(roots.old_install_dir.as_path()).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(roots.new_binary_path(), roots.old_binary_path()).unwrap();
        #[cfg(not(unix))]
        {
            fs::copy(roots.new_binary_path(), roots.old_binary_path()).unwrap();
            fs::remove_file(roots.new_binary_path()).unwrap();
            fs::remove_file(roots.old_binary_path()).unwrap();
        }
        let inv = detect(&roots);
        #[cfg(unix)]
        {
            assert!(inv.new_binary_present());
            assert_eq!(inv.old_program, OldProgram::IsAlias);
            assert!(!inv.needs_migration());
        }
        #[cfg(not(unix))]
        {
            // Windows: no symlink test path here; the hard-link case is covered
            // by migrate::alias's own tests.
            assert!(!inv.needs_migration() || inv.new_binary_present());
        }
        fs::remove_dir_all(&home).ok();
    }

    #[test]
    fn dangling_alias_is_not_an_old_program() {
        let home = temp_root("dangle");
        let roots = Roots::under(&home);
        fs::create_dir_all(roots.old_install_dir.as_path()).unwrap();
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(home.join("gone"), roots.old_binary_path()).unwrap();
            let inv = detect(&roots);
            assert_eq!(inv.old_program, OldProgram::Missing);
            assert!(!inv.needs_migration());
        }
        #[cfg(not(unix))]
        let _ = &roots;
        fs::remove_dir_all(&home).ok();
    }

    #[test]
    fn phantomchat_electron_profile_is_detected() {
        let home = temp_root("chat");
        let roots = Roots::under(&home);
        fs::create_dir_all(roots.phantomchat_user_data_dir()).unwrap();
        // An empty directory is not a profile.
        assert!(!detect(&roots).phantomchat.present());
        touch(&roots.phantomchat_user_data_dir().join("Preferences"));
        let inv = detect(&roots);
        assert!(inv.phantomchat.present());
        assert!(inv.needs_migration());
        assert_eq!(inv.phantomchat.user_data, roots.phantomchat_user_data_dir());
        fs::remove_dir_all(&home).ok();
    }

    #[test]
    fn phantomchat_user_data_dir_is_the_platform_user_data() {
        let home = Path::new("/home/u");
        let config = Path::new("/home/u/.config");
        assert_eq!(
            phantomchat_user_data_for(home, config, "linux"),
            PathBuf::from("/home/u/.config/phantomchat")
        );
        assert_eq!(
            phantomchat_user_data_for(home, config, "macos"),
            PathBuf::from("/home/u/Library/Application Support/phantomchat")
        );
        let win = phantomchat_user_data_for(home, config, "windows");
        assert_eq!(win.file_name().unwrap(), "phantomchat");
        if std::env::var_os("APPDATA").is_none() {
            assert_eq!(
                win,
                PathBuf::from("/home/u/AppData/Roaming/phantomchat"),
                "Windows userData is %APPDATA%\\phantomchat, not ~/.config"
            );
        }
    }

    #[test]
    fn desktop_app_data_dir_is_the_platform_app_data() {
        let home = Path::new("/home/u");
        let data = Path::new("/home/u/.local/share");
        assert_eq!(
            desktop_app_data_for(home, data, "linux"),
            PathBuf::from("/home/u/.local/share/ai.phantomyard.desktop")
        );
        assert_eq!(
            desktop_app_data_for(home, data, "macos"),
            PathBuf::from("/home/u/Library/Application Support/ai.phantomyard.desktop")
        );
        let win = desktop_app_data_for(home, data, "windows");
        assert_eq!(win.file_name().unwrap(), DESKTOP_APP_IDENTIFIER);
        if std::env::var_os("APPDATA").is_none() {
            assert_eq!(
                win,
                PathBuf::from("/home/u/AppData/Roaming/ai.phantomyard.desktop")
            );
        }
    }

    #[test]
    fn the_desktop_engine_root_is_app_data_plus_phantombot() {
        let home = temp_root("desktop-root");
        let roots = Roots::under(&home);
        assert_eq!(
            roots.desktop_engine_root(),
            home.join(".local")
                .join("share")
                .join(DESKTOP_APP_IDENTIFIER)
                .join("phantombot")
        );
        fs::remove_dir_all(&home).ok();
    }

    #[test]
    fn summary_names_the_parts() {
        let home = temp_root("summary");
        let roots = Roots::under(&home);
        touch(&roots.old_binary_path());
        fs::create_dir_all(roots.app_data_dir().join("personas").join("robbie")).unwrap();
        let s = detect(&roots).summary();
        assert!(s.contains("old phantombot at"));
        assert!(s.contains("1 persona(s)"));
        assert!(s.contains("NOT installed"));
        fs::remove_dir_all(&home).ok();
    }
}
