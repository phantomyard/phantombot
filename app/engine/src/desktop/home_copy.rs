//! One copy of the program per Linux PC, in the user's own folder.
//!
//! The .deb puts the app in /usr/bin, where every update needs a password, and
//! a phantombot from before the app keeps a second, engine-only copy in
//! `~/.local/bin`. So the app moves itself: started from /usr/bin it copies
//! itself to `~/.local/bin/phantomyard-ai`, makes `phantombot` there a link to
//! it and goes on as that copy ([`HomeCopy::enter`]). The phantom's service is
//! then restarted on it and watched ([`HomeCopy::settle`]); if it does not stay
//! up, everything that was there before is put back. Only after that may the
//! system package go ([`cleanup`]), with one password.
//!
//! Never in the way of another phantombot: one that lives elsewhere (a package
//! manager, /usr/local/bin) or is newer than the app means no move at all.

use std::{
    fs, io,
    os::unix::fs::{symlink, PermissionsExt},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::Duration,
};

use serde::{Deserialize, Serialize};

use super::scan;
use crate::migrate::alias::{ALIAS_NAME, TARGET_NAME};

/// Where the .deb puts the app.
pub const SYSTEM_PROGRAM: &str = "/usr/bin/phantomyard-ai";
/// Only the full program answers this one (src-tauri run_cli).
const PROBE_FLAG: &str = "--phantombot-probe";
const PROBE_TIMEOUT: Duration = Duration::from_secs(20);

const STATE_FILE: &str = "home-copy.json";
/// Next to the program, where the app and a phantom that updates itself both
/// find it whatever their environment says about data folders.
const LOCK_FILE: &str = ".phantomyard-ai.lock";
const BACKUP_DIR: &str = "before-home-copy";
/// A copy that never got as far as [`HomeCopy::settle`] this often is undone.
const MAX_TRIES: u32 = 3;

/// The phantom has to run this long, as one process, to count as well.
const STEADY: Duration = Duration::from_secs(20);
const SETTLE_LIMIT: Duration = Duration::from_secs(90);
const POLL: Duration = Duration::from_secs(1);

/// How long a "not now" to the cleanup lasts.
const ASK_AGAIN_MS: i64 = 7 * 24 * 60 * 60 * 1000;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Phase {
    #[default]
    None,
    /// The new program is in place; the phantom is not proven on it yet.
    Trying,
    Done,
    /// Undone. The same version is not tried again.
    Failed,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct State {
    pub phase: Phase,
    pub version: String,
    pub tries: u32,
    pub reason: Option<String>,
    pub cleanup_asked_at: Option<i64>,
}

/// What a program file is, from running it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Program {
    pub version: [u64; 3],
    /// Has the desktop app in it.
    pub full: bool,
}

pub type Probe<'a> = &'a dyn Fn(&Path) -> Option<Program>;

/// How the app starts.
#[derive(Debug, PartialEq, Eq)]
pub enum Enter {
    /// Go on as the program that was started; why, when that is worth a log line.
    Stay(Option<String>),
    /// Go on as this copy.
    Run(PathBuf),
}

/// The phantom's background service, as far as the move needs it.
pub trait Phantom {
    /// Whether there is one at all.
    fn installed(&self) -> bool;
    /// The program its service file starts.
    fn unit_program(&self) -> Option<PathBuf>;
    /// Point every service file at `program`.
    fn repoint(&mut self, program: &Path) -> Result<(), String>;
    fn active(&mut self) -> bool;
    fn restart(&mut self) -> Result<(), String>;
    /// The running process and its program.
    fn running(&mut self) -> Option<(u32, PathBuf)>;
}

#[derive(Debug, PartialEq, Eq)]
pub enum Settled {
    /// Nothing was waiting to be proven.
    Nothing,
    Good,
    /// The old state is back, and why.
    Undone(String),
}

pub struct HomeCopy {
    home: PathBuf,
    data_dir: PathBuf,
    system: PathBuf,
}

impl HomeCopy {
    /// `data_dir` is the app's own data folder.
    pub fn new(home: PathBuf, data_dir: PathBuf) -> Self {
        Self {
            home,
            data_dir,
            system: SYSTEM_PROGRAM.into(),
        }
    }

    #[cfg(test)]
    fn with_system(mut self, system: PathBuf) -> Self {
        self.system = system;
        self
    }

    fn bin(&self) -> PathBuf {
        self.home.join(".local/bin")
    }

    pub fn program(&self) -> PathBuf {
        self.bin().join(TARGET_NAME)
    }

    fn alias(&self) -> PathBuf {
        self.bin().join(ALIAS_NAME)
    }

    pub fn system(&self) -> &Path {
        &self.system
    }

    pub fn state(&self) -> State {
        fs::read(self.data_dir.join(STATE_FILE))
            .ok()
            .and_then(|raw| serde_json::from_slice(&raw).ok())
            .unwrap_or_default()
    }

    fn save(&self, state: &State) -> io::Result<()> {
        let raw = serde_json::to_vec_pretty(state)?;
        fs::create_dir_all(&self.data_dir)?;
        put_file(&self.data_dir.join(STATE_FILE), &raw, 0o600)
    }

    /// Called before the window opens. `exe` is the running program, `version`
    /// its own version.
    pub fn enter(
        &self,
        exe: &Path,
        version: &str,
        phantom: &mut dyn Phantom,
        env: &dyn Fn(&str) -> Option<String>,
        probe: Probe,
    ) -> Enter {
        if exe != self.system {
            return Enter::Stay(None);
        }
        match self.try_enter(version, phantom, env, probe) {
            Ok(enter) => enter,
            Err(why) => Enter::Stay(Some(format!("not moved: {why}"))),
        }
    }

    fn try_enter(
        &self,
        version: &str,
        phantom: &mut dyn Phantom,
        env: &dyn Fn(&str) -> Option<String>,
        probe: Probe,
    ) -> Result<Enter, String> {
        let ours = scan::parse_version(version).ok_or("this program has no version")?;
        let program = self.program();
        let here = || {
            let there = program.exists().then(|| probe(&program)).flatten();
            there.filter(|p| p.full && p.version >= ours)
        };
        // Two starts at once (login and a click): the second waits for the
        // copy, but not for the proof of one that is already there.
        let _lock = match self.lock(false).map_err(|e| e.to_string())? {
            Some(lock) => lock,
            None if here().is_some() => return Ok(Enter::Run(program)),
            None => self.wait_lock().map_err(|e| e.to_string())?,
        };
        let mut state = self.state();

        if let Some(there) = here() {
            if state.phase != Phase::Trying {
                return Ok(Enter::Run(program));
            }
            state.tries += 1;
            if state.tries <= MAX_TRIES {
                self.save(&state).map_err(|e| e.to_string())?;
                return Ok(Enter::Run(program));
            }
            let why = format!(
                "version {} did not get past its start",
                dotted(&there.version)
            );
            self.undo(&mut state, &why).map_err(|e| e.to_string())?;
            // The service may already have been moved to a file that is gone.
            if phantom.unit_program().is_some_and(|at| !at.exists()) {
                let _ = phantom.repoint(&self.system);
                let _ = phantom.restart();
            }
            return Ok(Enter::Stay(Some(format!("moved back: {why}"))));
        }
        if state.phase == Phase::Failed && state.version == version {
            return Ok(Enter::Stay(None));
        }
        if let Some(other) = self.elsewhere(phantom, env) {
            return Err(format!("phantombot runs from {}", other.display()));
        }
        // The phantom's data may already be in a newer version's format.
        for file in [&program, &self.alias()] {
            if let Some(there) = file.exists().then(|| probe(file)).flatten() {
                if there.version > ours {
                    let newer = dotted(&there.version);
                    return Err(format!("{} is newer ({newer})", file.display()));
                }
            }
        }

        let bytes = fs::read(&self.system).map_err(|e| e.to_string())?;
        self.place(&bytes, version, probe)?;
        if let Err(e) = super::command_links::put_on_path(&self.home, env) {
            crate::log::warn(
                "home copy: ~/.local/bin is not on PATH",
                &[("error", serde_json::json!(e.to_string()))],
            );
        }
        Ok(Enter::Run(program))
    }

    /// The app's own update: put `bytes` in place and prove the phantom on
    /// them, as one step for every other start, proof and update.
    pub fn install(
        &self,
        bytes: &[u8],
        version: &str,
        probe: Probe,
        phantom: &mut dyn Phantom,
        sleep: &mut dyn FnMut(Duration),
    ) -> Result<Settled, String> {
        let _lock = self.wait_lock().map_err(|e| e.to_string())?;
        self.place(bytes, version, probe)?;
        Ok(self.settle_locked(phantom, sleep))
    }

    /// Put `bytes`, a full program of `version`, in place of whatever is
    /// there. Everything it replaces is kept until [`Self::settle`]. The
    /// caller holds the lock.
    fn place(&self, bytes: &[u8], version: &str, probe: Probe) -> Result<(), String> {
        let text = |e: io::Error| e.to_string();
        let wanted = scan::parse_version(version).ok_or("the new program has no version")?;
        fs::create_dir_all(self.bin()).map_err(text)?;
        let next = self.bin().join(format!(".{TARGET_NAME}.new"));
        put_file(&next, bytes, 0o755).map_err(text)?;
        // Proven before anything is replaced: it starts here (the folder may
        // not allow programs) and is what it should be.
        let good = Program {
            version: wanted,
            full: true,
        };
        if probe(&next).as_ref() != Some(&good) {
            let _ = fs::remove_file(&next);
            return Err("the new program does not start from ~/.local/bin".into());
        }
        let mut state = self.state();
        // Still trying: the backup is of what was there before, keep that one.
        if state.phase != Phase::Trying {
            self.back_up().map_err(text)?;
        }
        state.phase = Phase::Trying;
        state.version = version.into();
        state.tries = 0;
        state.reason = None;
        self.save(&state).map_err(text)?;
        let placed = fs::rename(&next, self.program()).and_then(|()| self.link_alias());
        if let Err(e) = placed {
            let _ = fs::remove_file(&next);
            let why = e.to_string();
            self.undo(&mut state, &why).map_err(text)?;
            return Err(why);
        }
        Ok(())
    }

    fn link_alias(&self) -> io::Result<()> {
        let next = self.bin().join(format!(".{ALIAS_NAME}.new"));
        remove_if_there(&next)?;
        symlink(TARGET_NAME, &next)?;
        fs::rename(&next, self.alias())
    }

    /// Prove the phantom on the program that was put in place, or undo it.
    /// Blocks for as long as that takes.
    pub fn settle(&self, phantom: &mut dyn Phantom, sleep: &mut dyn FnMut(Duration)) -> Settled {
        // Without the lock another one may be at work: leave it as it is, the
        // next start settles it.
        match self.wait_lock() {
            Ok(_lock) => self.settle_locked(phantom, sleep),
            Err(_) => Settled::Nothing,
        }
    }

    fn settle_locked(&self, phantom: &mut dyn Phantom, sleep: &mut dyn FnMut(Duration)) -> Settled {
        let mut state = self.state();
        if state.phase != Phase::Trying {
            return Settled::Nothing;
        }
        let was = phantom.unit_program();
        // [`replace`] waits its turn, but a phantombot from before the lock
        // does not. A proof counts only for the file it started with, so a
        // file swapped meanwhile gets its own.
        let proven = loop {
            let file = file_id(&self.program());
            let proven = self.prove(phantom, sleep);
            if file_id(&self.program()) == file {
                break proven;
            }
        };
        let mut why = match proven {
            Ok(()) => {
                state.phase = Phase::Done;
                state.reason = None;
                state.tries = 0;
                // The backup goes last: without it there is nothing to undo.
                if self.save(&state).is_ok() {
                    let _ = fs::remove_dir_all(self.backup());
                }
                return Settled::Good;
            }
            Err(why) => why,
        };
        if let Err(e) = self.undo(&mut state, &why) {
            why = format!("{why}; and the old program could not be put back: {e}");
        }
        if phantom.installed() {
            if let Some(was) = was {
                let _ = phantom.repoint(&was);
            }
            if let Err(e) = phantom.restart() {
                why = format!("{why}; and the phantom could not be restarted: {e}");
            }
        }
        Settled::Undone(why)
    }

    fn prove(
        &self,
        phantom: &mut dyn Phantom,
        sleep: &mut dyn FnMut(Duration),
    ) -> Result<(), String> {
        if !phantom.installed() {
            return Ok(());
        }
        // A phantom its owner stopped stays stopped.
        let active = phantom.active();
        let program = self.program();
        phantom.repoint(&program)?;
        if !active {
            return Ok(());
        }
        phantom.restart()?;
        let mut waited = Duration::ZERO;
        let mut steady: Option<(u32, Duration)> = None;
        while waited < SETTLE_LIMIT {
            sleep(POLL);
            waited += POLL;
            steady = match phantom.running() {
                Some((pid, at)) if same_place(&at, &program) => match steady {
                    Some((same, since)) if same == pid => {
                        if waited - since >= STEADY {
                            return Ok(());
                        }
                        Some((pid, since))
                    }
                    _ => Some((pid, waited)),
                },
                _ => None,
            };
        }
        Err("the phantom did not stay up on it".into())
    }

    fn backup(&self) -> PathBuf {
        self.data_dir.join(BACKUP_DIR)
    }

    fn back_up(&self) -> io::Result<()> {
        let dir = self.backup();
        match fs::remove_dir_all(&dir) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
            _ => fs::create_dir_all(&dir)?,
        }
        for name in [TARGET_NAME, ALIAS_NAME] {
            copy_entry(&self.bin().join(name), &dir.join(name))?;
        }
        Ok(())
    }

    /// Everything as it was before [`Self::place`].
    fn undo(&self, state: &mut State, why: &str) -> io::Result<()> {
        let dir = self.backup();
        if !dir.is_dir() {
            return Err(io::Error::other("the backup is gone"));
        }
        for name in [TARGET_NAME, ALIAS_NAME] {
            let saved = dir.join(name);
            let place = self.bin().join(name);
            if fs::symlink_metadata(&saved).is_err() {
                remove_if_there(&place)?;
                continue;
            }
            let next = self.bin().join(format!(".{name}.old"));
            copy_entry(&saved, &next)?;
            fs::rename(&next, &place)?;
        }
        state.phase = Phase::Failed;
        state.reason = Some(why.into());
        self.save(state)?;
        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }

    /// A live phantombot that is neither the app nor in `~/.local/bin`.
    fn elsewhere(
        &self,
        phantom: &dyn Phantom,
        env: &dyn Fn(&str) -> Option<String>,
    ) -> Option<PathBuf> {
        let real = |path: &Path| fs::canonicalize(path).ok();
        let bin = real(&self.bin());
        let system = real(&self.system);
        let mut found = scan::phantombot_candidates(env, false, &self.home);
        found.push(self.program());
        found.extend(
            phantom
                .installed()
                .then(|| phantom.unit_program())
                .flatten(),
        );
        found.into_iter().find(|path| {
            real(path).is_some_and(|at| {
                Some(&at) != system.as_ref() && at.parent().map(Path::to_owned) != bin
            })
        })
    }

    fn wait_lock(&self) -> io::Result<fs::File> {
        self.lock(true)?
            .ok_or_else(|| io::ErrorKind::WouldBlock.into())
    }

    /// Held for every change to the copy, its proof and its state. `None`:
    /// someone else has it, and this caller does not `wait`.
    fn lock(&self, wait: bool) -> io::Result<Option<fs::File>> {
        fs::create_dir_all(self.bin())?;
        fs::create_dir_all(&self.data_dir)?;
        flock(fs::File::create(self.bin().join(LOCK_FILE))?, wait)
    }

    /// Whether to ask about the system package now.
    pub fn cleanup_due(&self, now_ms: i64) -> bool {
        let state = self.state();
        // A clock that jumped back must not silence the question for good.
        let waited = state
            .cleanup_asked_at
            .is_none_or(|at| at > now_ms || now_ms - at >= ASK_AGAIN_MS);
        state.phase == Phase::Done && self.system.exists() && waited
    }

    pub fn cleanup_asked(&self, now_ms: i64) -> io::Result<()> {
        let _lock = self.wait_lock()?;
        let mut state = self.state();
        state.cleanup_asked_at = Some(now_ms);
        self.save(&state)
    }
}

fn flock(file: fs::File, wait: bool) -> io::Result<Option<fs::File>> {
    use std::os::fd::AsRawFd;
    let how = libc::LOCK_EX | if wait { 0 } else { libc::LOCK_NB };
    loop {
        // SAFETY: flock on a descriptor this function owns; dropping the file
        // releases it.
        if unsafe { libc::flock(file.as_raw_fd(), how) } == 0 {
            return Ok(Some(file));
        }
        let error = io::Error::last_os_error();
        match error.kind() {
            io::ErrorKind::Interrupted => {}
            io::ErrorKind::WouldBlock => return Ok(None),
            _ => return Err(error),
        }
    }
}

/// `phantombot update` and `/update` put their download in place of `target`
/// through here, under the same lock as the app's move, proof and way back.
/// `was` is the file that was there when the update began. Refused rather than
/// waited for: the download was chosen for the file the app is just replacing.
pub fn replace<T>(
    target: &Path,
    was: Option<(u64, u64)>,
    swap: impl FnOnce() -> Result<T, String>,
) -> Result<T, String> {
    let lock = target.with_file_name(LOCK_FILE);
    // The app makes it on its first start; a server never has one.
    if !lock.exists() {
        return swap();
    }
    let lock = fs::File::options().write(true).open(&lock);
    let Some(_lock) = lock
        .and_then(|file| flock(file, false))
        .map_err(|e| format!("the program is not free to be replaced: {e}"))?
    else {
        return Err(
            "the desktop app is checking a new version right now; try again in two minutes".into(),
        );
    };
    if file_id(target) != was {
        return Err("the program was replaced since this update began; run it again".into());
    }
    swap()
}

/// The path the running program was started from. Linux adds ` (deleted)` once
/// an update has replaced the file.
pub fn started_from(exe: &Path) -> PathBuf {
    match exe.to_str().and_then(|s| s.strip_suffix(" (deleted)")) {
        Some(path) if !exe.exists() => path.into(),
        _ => exe.into(),
    }
}

/// Whether the running full program is the copy in the user's own folder,
/// which updates itself by replacing that one file.
pub fn is_home_program(exe: &Path, home: &Path) -> bool {
    same_place(
        &started_from(exe),
        &home.join(".local/bin").join(TARGET_NAME),
    )
}

/// Linux names a running program by its real path, while the home folder (or
/// one on the way to `~/.local/bin`) may be a link. Only the folders are looked
/// up: the file itself may just have been replaced.
fn same_place(a: &Path, b: &Path) -> bool {
    let folder = |file: &Path| file.parent().and_then(|dir| fs::canonicalize(dir).ok());
    a == b || (a.file_name() == b.file_name() && folder(a).is_some() && folder(a) == folder(b))
}

/// Which file is at `path`: a file put in its place is another one.
pub fn file_id(path: &Path) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    fs::metadata(path).ok().map(|m| (m.dev(), m.ino()))
}

fn dotted(version: &[u64; 3]) -> String {
    let [a, b, c] = version;
    format!("{a}.{b}.{c}")
}

fn remove_if_there(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

/// Write a file whole or not at all.
fn put_file(path: &Path, bytes: &[u8], mode: u32) -> io::Result<()> {
    use std::io::Write;
    let mut name = path.file_name().unwrap_or_default().to_owned();
    name.push(".part");
    let part = path.with_file_name(name);
    let mut file = fs::File::create(&part)?;
    file.write_all(bytes)?;
    file.set_permissions(fs::Permissions::from_mode(mode))?;
    file.sync_all()?;
    drop(file);
    fs::rename(&part, path)
}

/// Copy a program or a link as it is; nothing there is nothing to copy.
fn copy_entry(from: &Path, to: &Path) -> io::Result<()> {
    remove_if_there(to)?;
    match fs::symlink_metadata(from) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
        Ok(meta) if meta.is_symlink() => symlink(fs::read_link(from)?, to),
        Ok(_) => fs::copy(from, to).map(drop),
    }
}

/// The real [`Probe`].
pub fn probe(file: &Path) -> Option<Program> {
    let run = |flag: &str| {
        let mut child = Command::new(file)
            .arg(flag)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .ok()?;
        let deadline = std::time::Instant::now() + PROBE_TIMEOUT;
        while child.try_wait().ok()?.is_none() {
            if std::time::Instant::now() > deadline {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let out = child.wait_with_output().ok()?;
        out.status
            .success()
            .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
    };
    Some(Program {
        version: scan::parse_version(&run("--version")?)?,
        full: run(PROBE_FLAG).is_some_and(|out| out.contains("phantombot probe: ok")),
    })
}

/// The phantom's systemd user service.
pub struct SystemdPhantom {
    unit: PathBuf,
}

impl SystemdPhantom {
    pub fn new(home: &Path) -> Self {
        Self {
            unit: crate::services::systemd::default_unit_path_in(home),
        }
    }
}

impl Phantom for SystemdPhantom {
    fn installed(&self) -> bool {
        self.unit.exists()
    }

    fn unit_program(&self) -> Option<PathBuf> {
        exec_start(&fs::read_to_string(&self.unit).ok()?)
    }

    fn repoint(&mut self, program: &Path) -> Result<(), String> {
        use crate::update::action::{HealOutcome, UpdateHost};
        let already = self.unit_program().as_deref() == Some(program);
        match crate::update::host::SystemUpdateHost::new().heal_units(&program.to_string_lossy()) {
            HealOutcome::Healed { .. } => Ok(()),
            HealOutcome::Skipped if already => Ok(()),
            HealOutcome::Skipped => Err("the phantom's service manager is not reachable".into()),
            HealOutcome::Failed(why) => Err(why),
        }
    }

    fn active(&mut self) -> bool {
        crate::services::platform::default_service_control().is_active()
    }

    fn restart(&mut self) -> Result<(), String> {
        let done = crate::services::platform::default_service_control().restart();
        if done.ok {
            return Ok(());
        }
        Err(done.stderr.unwrap_or_else(|| "it did not restart".into()))
    }

    fn running(&mut self) -> Option<(u32, PathBuf)> {
        let unit = self.unit.file_name()?.to_str()?;
        let out = Command::new("systemctl")
            .args(["--user", "show", "-p", "MainPID", "--value", unit])
            .stdin(Stdio::null())
            .output()
            .ok()?;
        let pid = String::from_utf8_lossy(&out.stdout).trim().parse().ok()?;
        if pid == 0 {
            return None;
        }
        Some((pid, fs::read_link(format!("/proc/{pid}/exe")).ok()?))
    }
}

/// The program in a unit's `ExecStart=`, quoted (`systemd::quote_arg`) or bare.
fn exec_start(unit: &str) -> Option<PathBuf> {
    let line = unit.lines().find_map(|l| l.strip_prefix("ExecStart="))?;
    let Some(quoted) = line.strip_prefix('"') else {
        return line.split_whitespace().next().map(PathBuf::from);
    };
    let mut path = String::new();
    let mut chars = quoted.chars();
    while let Some(c) = chars.next() {
        match c {
            '"' => return Some(path.into()),
            '\\' => path.extend(chars.next()),
            c => path.push(c),
        }
    }
    None
}

/// Taking away the system package, once the copy in the home folder is proven.
pub mod cleanup {
    use std::path::Path;

    /// Runs a program and answers its output when it succeeded.
    pub type Run<'a> = &'a dyn Fn(&str, &[&str]) -> Option<String>;

    #[derive(Debug, PartialEq, Eq)]
    pub struct Plan {
        pub package: String,
        /// The window libraries the package brought in. Marked as wanted, or
        /// the next `apt autoremove` takes them and the app stops opening.
        pub libraries: Vec<String>,
    }

    /// `None`: no package owns `program`, so there is nothing to take away.
    pub fn plan(program: &Path, run: Run) -> Option<Plan> {
        let owner = run("dpkg-query", &["-S", program.to_str()?])?;
        let package = owner.lines().next()?.split(':').next()?.trim().to_owned();
        let depends = run("dpkg-query", &["-W", "-f", "${Depends}", &package])?;
        let installed = run(
            "dpkg-query",
            &["-W", "-f", "${db:Status-Status}\t${Package}\t${Provides}\n"],
        )?;
        // A name may only exist as something another package provides
        // (libgtk-3-0 is libgtk-3-0t64 on newer systems).
        let mut libraries: Vec<String> = Vec::new();
        for wanted in names(&depends) {
            for line in installed.lines() {
                let mut part = line.split('\t');
                let (Some("installed"), Some(name)) = (part.next(), part.next()) else {
                    continue;
                };
                let provides = part.next().unwrap_or_default();
                let matches = name == wanted || names(provides).any(|p| p == wanted);
                if matches && !libraries.iter().any(|l| l == name) {
                    libraries.push(name.into());
                }
            }
        }
        Some(Plan { package, libraries })
    }

    /// The package names in a Depends or Provides field.
    fn names(field: &str) -> impl Iterator<Item = &str> {
        field
            .split([',', '|'])
            .filter_map(|one| one.split_whitespace().next())
            .map(|name| name.split(':').next().unwrap_or(name))
    }

    /// Exit code of [`SCRIPT`]: someone else on this PC still needs it.
    pub const SHARED: i32 = 3;

    /// Runs as root: package, the caller's uid, then the libraries. Anyone
    /// else with the app's data counts as needing the package until their own
    /// copy is there, proven ([`super::Phase::Done`]) and in their menu.
    const SCRIPT: &str = r#"set -eu
package=$1 caller=$2
shift 2
moved() {
  state=$1/.local/share/ai.phantomyard.desktop/home-copy.json
  entry="$1/.local/share/applications/Phantomyard Desktop.desktop"
  program=$1/.local/bin/phantomyard-ai
  [ -f "$program" ] && [ -x "$program" ] &&
    [ -f "$state" ] && grep -q '"phase": *"done"' "$state" &&
    [ -f "$entry" ] && opens "$program" "$(readlink -f "$1/.local/bin")/phantomyard-ai" <"$entry"
}
# Whether the menu entry shows and starts one of two paths of the same program.
# Anything it cannot tell of counts as no.
opens() {
  A=$1 B=$2 awk '
    function ours(v) { return v == ENVIRON["A"] || v == ENVIRON["B"] }
    { gsub(/^[ \t]+|[ \t\r]+$/, "") }
    /^\[/ { main = $0 == "[Desktop Entry]"; next }
    !main || !(eq = index($0, "=")) { next }
    {
      key = substr($0, 1, eq - 1); value = substr($0, eq + 1)
      sub(/[ \t]+$/, "", key); sub(/^[ \t]+/, "", value)
    }
    key == "Exec" {
      if (value ~ /^"/) {
        value = substr(value, 2); end = index(value, "\"")
        rest = substr(value, end + 1)
        if (!end || rest !~ /^([ \t]|$)/) value = ""
        else value = substr(value, 1, end - 1)
      } else sub(/[ \t].*/, "", value)
      if (ours(value)) starts = 1; else hides = 1
    }
    key == "TryExec" && !ours(value) { hides = 1 }
    (key == "Hidden" || key == "NoDisplay") && value != "false" { hides = 1 }
    key == "OnlyShowIn" || key == "NotShowIn" { hides = 1 }
    END { exit !(starts && !hides) }
  '
}
getent passwd | while IFS=: read -r _ _ uid _ _ home _; do
  if [ "$uid" != "$caller" ] && [ "$uid" -ge 1000 ] &&
    [ -e "$home/.local/share/ai.phantomyard.desktop" ] && ! moved "$home"; then
    exit 3
  fi
done
if [ $# -gt 0 ] && command -v apt-mark >/dev/null; then
  apt-mark manual "$@" >/dev/null
fi
exec dpkg --remove "$package"
"#;

    /// The arguments for `pkexec`.
    pub fn command(plan: &Plan, uid: u32) -> Vec<String> {
        let mut args: Vec<String> = ["/bin/sh", "-c", SCRIPT, "sh", &plan.package]
            .map(String::from)
            .into();
        args.push(uid.to_string());
        args.extend(plan.libraries.iter().cloned());
        args
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Programs here are text files: `full 1.1.20` or `engine 1.1.10`.
    fn read(file: &Path) -> Option<Program> {
        let text = fs::read_to_string(file).ok()?;
        let (kind, version) = text.split_once(' ')?;
        Some(Program {
            version: scan::parse_version(version)?,
            full: kind == "full",
        })
    }

    #[derive(Default)]
    struct Fake {
        unit: Option<PathBuf>,
        active: bool,
        /// Versions that do not stay up.
        breaks_on: Option<&'static str>,
        cannot_repoint: bool,
        restarts: Vec<PathBuf>,
        pid: u32,
    }

    impl Phantom for Fake {
        fn installed(&self) -> bool {
            self.unit.is_some()
        }
        fn unit_program(&self) -> Option<PathBuf> {
            self.unit.clone()
        }
        fn repoint(&mut self, program: &Path) -> Result<(), String> {
            if self.cannot_repoint {
                return Err("no bus".into());
            }
            self.unit = Some(program.into());
            Ok(())
        }
        fn active(&mut self) -> bool {
            self.active
        }
        fn restart(&mut self) -> Result<(), String> {
            self.restarts.extend(self.unit.clone());
            self.pid += 1;
            Ok(())
        }
        fn running(&mut self) -> Option<(u32, PathBuf)> {
            let at = fs::canonicalize(self.unit.as_ref()?).ok()?;
            if fs::read_to_string(&at).ok().as_deref() == self.breaks_on {
                self.pid += 1; // a crash loop: another process every time
            }
            Some((self.pid, at))
        }
    }

    struct Pc {
        _dir: tempfile::TempDir,
        root: PathBuf,
        copy: HomeCopy,
        phantom: Fake,
    }

    /// A PC with the app 1.1.20 installed from the package.
    fn pc() -> Pc {
        let dir = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(dir.path()).unwrap();
        let system = root.join("usr/bin/phantomyard-ai");
        write(&system, "full 1.1.20");
        let copy = HomeCopy::new(root.join("home"), root.join("data")).with_system(system);
        Pc {
            _dir: dir,
            root,
            copy,
            phantom: Fake::default(),
        }
    }

    fn write(file: &Path, text: &str) {
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(file, text).unwrap();
    }

    impl Pc {
        /// The engine-only phantombot of before the app, with its service.
        fn with_phantombot(mut self, version: &str) -> Self {
            write(&self.copy.program(), &format!("engine {version}"));
            symlink(TARGET_NAME, self.copy.alias()).unwrap();
            self.phantom.unit = Some(self.copy.program());
            self.phantom.active = true;
            self
        }

        fn enter(&mut self) -> Enter {
            let path = self.root.join("tools").display().to_string();
            let env = |name: &str| (name == "PATH").then(|| path.clone());
            let system = self.copy.system.clone();
            self.copy
                .enter(&system, "1.1.20", &mut self.phantom, &env, &read)
        }

        fn settle(&mut self) -> Settled {
            self.copy.settle(&mut self.phantom, &mut |_| {})
        }

        fn install(&mut self, program: &str, version: &str) -> Result<Settled, String> {
            let bytes = program.as_bytes();
            self.copy
                .install(bytes, version, &read, &mut self.phantom, &mut |_| {})
        }

        fn at(&self, path: &Path) -> String {
            fs::read_to_string(path).unwrap_or_else(|_| "nothing".into())
        }

        fn stays(&mut self, why: &str) {
            let Enter::Stay(Some(said)) = self.enter() else {
                panic!("should stay because of: {why}");
            };
            assert!(said.contains(why), "{said}");
        }
    }

    #[test]
    fn two_copies_become_one() {
        let mut pc = pc().with_phantombot("1.1.10");
        let program = pc.copy.program();
        assert_eq!(pc.enter(), Enter::Run(program.clone()));
        assert_eq!(pc.at(&program), "full 1.1.20");
        assert_eq!(
            fs::read_link(pc.copy.alias()).unwrap(),
            Path::new(TARGET_NAME)
        );
        assert!(!pc.copy.cleanup_due(0), "not before the phantom is proven");

        assert_eq!(pc.settle(), Settled::Good);
        assert_eq!(pc.phantom.restarts, std::slice::from_ref(&program));
        assert_eq!(pc.copy.state().phase, Phase::Done);
        assert!(!pc.copy.backup().exists());
        let left: Vec<_> = fs::read_dir(pc.copy.bin()).unwrap().collect();
        assert_eq!(left.len(), 3, "the two names and the lock: {left:?}");

        // The next start goes straight on, and nothing is restarted again.
        assert_eq!(pc.enter(), Enter::Run(program));
        assert_eq!(pc.settle(), Settled::Nothing);
        assert_eq!(pc.phantom.restarts.len(), 1);
    }

    /// `/home` or `~/.local` on another disk. The running program's path is
    /// then never the one below the home folder.
    #[test]
    fn a_home_behind_a_link_is_the_same_home() {
        for linked in ["home", "home/.local"] {
            let pc = pc();
            let real = pc.root.join("disk");
            fs::create_dir_all(real.join(".local/bin")).unwrap();
            fs::create_dir_all(real.join("bin")).unwrap();
            let link = pc.root.join(linked);
            fs::create_dir_all(link.parent().unwrap()).unwrap();
            symlink(&real, &link).unwrap();

            let mut pc = pc.with_phantombot("1.1.10");
            assert!(matches!(pc.enter(), Enter::Run(_)));
            let exe = fs::canonicalize(pc.copy.program()).unwrap();
            assert_ne!(exe, pc.copy.program());
            assert!(is_home_program(&exe, &pc.copy.home), "{linked}");
            assert_eq!(pc.settle(), Settled::Good, "{linked}");

            // Replaced while it runs, and another program in that folder.
            fs::remove_file(&exe).unwrap();
            let replaced = PathBuf::from(format!("{} (deleted)", exe.display()));
            assert!(is_home_program(&replaced, &pc.copy.home), "{linked}");
            assert!(!is_home_program(
                &exe.with_file_name("phantombot"),
                &pc.copy.home
            ));
        }
    }

    #[test]
    fn a_new_pc_gets_its_copy_and_its_service_is_moved() {
        let mut pc = pc();
        assert!(matches!(pc.enter(), Enter::Run(_)));
        assert_eq!(pc.settle(), Settled::Good);
        assert!(pc.phantom.restarts.is_empty());

        // The phantom was installed from the package's own command, and is off.
        let mut pc = self::pc();
        pc.phantom.unit = Some(pc.copy.system.clone());
        assert!(matches!(pc.enter(), Enter::Run(_)));
        assert_eq!(pc.settle(), Settled::Good);
        assert_eq!(pc.phantom.unit, Some(pc.copy.program()));
        assert!(
            pc.phantom.restarts.is_empty(),
            "a stopped phantom stays stopped"
        );
    }

    #[test]
    fn a_phantom_that_does_not_stay_up_gets_its_old_program_back() {
        let mut pc = pc().with_phantombot("1.1.10");
        pc.phantom.breaks_on = Some("full 1.1.20");
        assert!(matches!(pc.enter(), Enter::Run(_)));
        assert!(matches!(pc.settle(), Settled::Undone(_)));
        assert_eq!(pc.at(&pc.copy.program()), "engine 1.1.10");
        assert_eq!(pc.at(&pc.copy.alias()), "engine 1.1.10");
        assert_eq!(pc.phantom.restarts.len(), 2, "and is started on it again");
        assert!(!pc.copy.cleanup_due(0));
        // Not tried again with this version.
        assert_eq!(pc.enter(), Enter::Stay(None));

        // Its service files could not be changed: the same.
        let mut pc = self::pc();
        pc.phantom.unit = Some(pc.copy.system.clone());
        pc.phantom.active = true;
        pc.phantom.cannot_repoint = true;
        assert!(matches!(pc.enter(), Enter::Run(_)));
        assert!(matches!(pc.settle(), Settled::Undone(_)));
        assert!(!pc.copy.program().exists());
        assert!(fs::symlink_metadata(pc.copy.alias()).is_err());
    }

    #[test]
    fn a_copy_that_never_gets_going_is_undone() {
        let mut pc = pc();
        pc.phantom.unit = Some(pc.copy.system.clone());
        for _ in 0..=MAX_TRIES {
            assert!(matches!(pc.enter(), Enter::Run(_)));
        }
        // The app got as far as moving the service, and no further.
        pc.phantom.unit = Some(pc.copy.program());
        pc.stays("moved back");
        assert!(!pc.copy.program().exists());
        assert_eq!(pc.phantom.unit, Some(pc.copy.system.clone()));
    }

    #[test]
    fn another_phantombot_is_never_in_the_way() {
        // A newer one: its data may be in a newer format.
        let mut newer = pc().with_phantombot("1.1.21");
        newer.stays("is newer");
        assert_eq!(newer.at(&newer.copy.program()), "engine 1.1.21");

        // One a package manager owns, on PATH or as the service.
        let mut managed = pc();
        let tool = managed.root.join("tools/phantombot");
        write(&tool, "engine 1.1.10");
        managed.stays("runs from");
        fs::remove_file(&tool).unwrap();
        let service = managed.root.join("mise/phantombot");
        write(&service, "engine 1.1.10");
        managed.phantom.unit = Some(service.clone());
        managed.stays("runs from");
        // Or linked from the usual place.
        managed.phantom.unit = None;
        fs::create_dir_all(managed.copy.bin()).unwrap();
        symlink(&service, managed.copy.alias()).unwrap();
        managed.stays("runs from");
        assert!(!managed.copy.program().exists());
    }

    #[test]
    fn a_folder_that_runs_no_programs_changes_nothing() {
        let mut pc = pc().with_phantombot("1.1.10");
        let system = pc.copy.system.clone();
        let refuses = |file: &Path| (!file.ends_with(".phantomyard-ai.new")).then(|| read(file))?;
        let entered = pc
            .copy
            .enter(&system, "1.1.20", &mut pc.phantom, &|_| None, &refuses);
        assert!(matches!(entered, Enter::Stay(Some(_))));
        assert_eq!(pc.at(&pc.copy.program()), "engine 1.1.10");
        let left = fs::read_dir(pc.copy.bin()).unwrap().count();
        assert_eq!(left, 3, "the two names and the lock");
    }

    #[test]
    fn a_newer_package_replaces_the_copy_and_an_older_one_does_not() {
        let mut pc = pc();
        assert!(matches!(pc.enter(), Enter::Run(_)));
        assert_eq!(pc.settle(), Settled::Good);
        let program = pc.copy.program();
        write(&program, "full 1.1.19");
        assert!(matches!(pc.enter(), Enter::Run(_)));
        assert_eq!(pc.at(&program), "full 1.1.20");
        assert_eq!(pc.settle(), Settled::Good);
        write(&program, "full 1.1.30");
        assert!(matches!(pc.enter(), Enter::Run(_)));
        assert_eq!(pc.at(&program), "full 1.1.30");
    }

    #[test]
    fn an_update_is_put_in_place_the_same_way() {
        let mut pc = pc().with_phantombot("1.1.10");
        pc.enter();
        pc.settle();
        let program = pc.copy.program();
        // The engine-only build is refused, whatever its version.
        assert!(pc.install("engine 1.1.30", "1.1.30").is_err());
        assert_eq!(pc.at(&program), "full 1.1.20");

        pc.phantom.breaks_on = Some("full 1.1.30");
        let broken = pc.install("full 1.1.30", "1.1.30");
        assert!(matches!(broken, Ok(Settled::Undone(_))));
        assert_eq!(pc.at(&program), "full 1.1.20");
        // The app started from the package goes on using the copy.
        assert_eq!(pc.enter(), Enter::Run(program));
    }

    /// The app's update while the start's proof still runs: it waits, and
    /// neither one's outcome lands on the other's program.
    #[test]
    fn a_proof_and_an_update_at_once_take_turns() {
        use std::sync::mpsc;
        for first_breaks in [false, true] {
            let mut pc = pc().with_phantombot("1.1.10");
            pc.enter();
            pc.phantom.breaks_on = first_breaks.then_some("full 1.1.20");
            let program = pc.copy.program();
            let system = pc.copy.system.clone();
            let update =
                HomeCopy::new(pc.root.join("home"), pc.root.join("data")).with_system(system);
            let mut its_phantom = Fake {
                unit: Some(program.clone()),
                active: true,
                ..Fake::default()
            };
            let (proving, started) = mpsc::channel();
            let (done, finished) = mpsc::channel();
            let updater = std::thread::spawn(move || {
                started.recv().unwrap();
                let to = b"full 1.1.30";
                let end = update.install(to, "1.1.30", &read, &mut its_phantom, &mut |_| {});
                done.send(()).unwrap();
                end
            });
            let mut polls = 0;
            let first = pc.copy.settle(&mut pc.phantom, &mut |_| {
                polls += 1;
                if polls == 1 {
                    proving.send(()).unwrap();
                    let early = finished.recv_timeout(Duration::from_millis(300));
                    assert!(early.is_err(), "the update did not wait");
                }
                assert_eq!(fs::read_to_string(&program).unwrap(), "full 1.1.20");
            });
            assert_eq!(matches!(first, Settled::Undone(_)), first_breaks);
            assert_eq!(updater.join().unwrap(), Ok(Settled::Good));
            assert_eq!(pc.at(&program), "full 1.1.30");
            let state = pc.copy.state();
            assert_eq!((state.phase, &*state.version), (Phase::Done, "1.1.30"));
        }
    }

    #[test]
    fn a_start_during_the_proof_does_not_wait_for_it() {
        let mut pc = pc();
        pc.enter();
        let before = pc.copy.state();
        let lock = pc.copy.wait_lock().unwrap();
        assert_eq!(pc.enter(), Enter::Run(pc.copy.program()));
        assert_eq!(pc.copy.state(), before, "not one of its tries");
        drop(lock);
    }

    #[test]
    fn a_file_swapped_during_its_proof_gets_a_proof_of_its_own() {
        // `/update` puts 1.1.30 there just as 1.1.20 runs out of time.
        let mut pc = pc().with_phantombot("1.1.10");
        pc.enter();
        pc.phantom.breaks_on = Some("full 1.1.20");
        let program = pc.copy.program();
        let mut polls = 0;
        let settled = pc.copy.settle(&mut pc.phantom, &mut |_| {
            polls += 1;
            if polls == SETTLE_LIMIT.as_secs() {
                put_file(&program, b"full 1.1.30", 0o755).unwrap();
            }
        });
        assert_eq!(settled, Settled::Good);
        assert_eq!(pc.at(&pc.copy.program()), "full 1.1.30");

        // The other way round: the first one's good run proves nothing.
        let mut pc = self::pc().with_phantombot("1.1.10");
        pc.enter();
        pc.phantom.breaks_on = Some("full 1.1.30");
        let mut polls = 0;
        let program = pc.copy.program();
        let settled = pc.copy.settle(&mut pc.phantom, &mut |_| {
            polls += 1;
            if polls == STEADY.as_secs() + 1 {
                put_file(&program, b"full 1.1.30", 0o755).unwrap();
            }
        });
        assert!(matches!(settled, Settled::Undone(_)));
        assert_eq!(pc.at(&pc.copy.program()), "engine 1.1.10");
    }

    /// Tries something at every step of a proof and of the way back.
    struct Meddled<'a> {
        phantom: Fake,
        meddle: &'a dyn Fn(&str),
    }

    impl Phantom for Meddled<'_> {
        fn installed(&self) -> bool {
            self.phantom.installed()
        }
        fn unit_program(&self) -> Option<PathBuf> {
            self.phantom.unit_program()
        }
        fn repoint(&mut self, program: &Path) -> Result<(), String> {
            (self.meddle)("repoint");
            self.phantom.repoint(program)
        }
        fn active(&mut self) -> bool {
            self.phantom.active()
        }
        fn restart(&mut self) -> Result<(), String> {
            (self.meddle)("restart");
            self.phantom.restart()
        }
        fn running(&mut self) -> Option<(u32, PathBuf)> {
            (self.meddle)("running");
            self.phantom.running()
        }
    }

    /// The real updater, started while a proof runs: never between a proof's
    /// last look at the file and what is done about it.
    #[test]
    fn an_update_from_the_chat_never_lands_in_a_proof_or_its_way_back() {
        use crate::update::{action::UpdateHost, binary::ApplyUpdateOpts, host::SystemUpdateHost};
        for breaks in [false, true] {
            let mut pc = pc().with_phantombot("1.1.10");
            pc.enter();
            pc.phantom.breaks_on = breaks.then_some("full 1.1.20");
            let program = pc.copy.program();
            let download = pc.root.join("download");
            write(&download, "full 1.1.30");
            let opts = ApplyUpdateOpts {
                temp_path: download.clone(),
                target_path: program.clone(),
                proc_platform: Some("linux".into()),
            };
            let tried = std::cell::RefCell::new(Vec::new());
            let swap = |at: &str| {
                let said = SystemUpdateHost::new().swap(&opts).unwrap_err();
                assert!(said.contains("right now"), "{at}: {said}");
                tried.borrow_mut().push(at.to_owned());
            };
            let mut phantom = Meddled {
                phantom: std::mem::take(&mut pc.phantom),
                meddle: &swap,
            };
            let settled = pc.copy.settle(&mut phantom, &mut |_| swap("sleep"));
            assert_eq!(matches!(settled, Settled::Undone(_)), breaks);
            let steps = tried.borrow();
            let last = steps.last().unwrap();
            // After an undo the last step is the restart on the old program.
            assert_eq!(last, if breaks { "restart" } else { "running" });
            let now = if breaks {
                "engine 1.1.10"
            } else {
                "full 1.1.20"
            };
            assert_eq!(pc.at(&program), now);

            // Its turn now, but not over another file than it was chosen for.
            let to_other = replace(&program, Some((0, 0)), || Ok(()));
            assert!(to_other.unwrap_err().contains("run it again"));
            let swapped = replace(&program, file_id(&program), || {
                assert!(pc.copy.lock(false).unwrap().is_none(), "it has the lock");
                fs::rename(&download, &program).map_err(|e| e.to_string())
            });
            assert_eq!(swapped, Ok(()));
            assert_eq!(pc.at(&program), "full 1.1.30");
        }
        // A server has no lock, and gets none.
        let dir = tempfile::tempdir().unwrap();
        let server = dir.path().join(TARGET_NAME);
        assert_eq!(replace(&server, None, || Ok(1)), Ok(1));
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[test]
    fn the_cleanup_is_asked_once_a_week_and_only_while_there_is_one() {
        const DAY: i64 = 24 * 60 * 60 * 1000;
        let mut pc = pc();
        pc.enter();
        pc.settle();
        assert!(pc.copy.cleanup_due(DAY));
        pc.copy.cleanup_asked(DAY).unwrap();
        assert!(!pc.copy.cleanup_due(7 * DAY));
        assert!(pc.copy.cleanup_due(8 * DAY));
        assert!(pc.copy.cleanup_due(0), "the clock went back");
        fs::remove_file(pc.copy.system()).unwrap();
        assert!(!pc.copy.cleanup_due(8 * DAY));
    }

    #[test]
    fn the_cleanup_keeps_the_window_libraries() {
        let run = |_: &str, args: &[&str]| {
            Some(match args[..] {
                ["-S", _] => "phantomyard-desktop: /usr/bin/phantomyard-ai\n".into(),
                [_, _, "${Depends}", "phantomyard-desktop"] => {
                    "libayatana-appindicator3-1, libwebkit2gtk-4.1-0 (>= 2), libgtk-3-0".into()
                }
                _ => "installed\tlibwebkit2gtk-4.1-0\t\n\
                      installed\tlibgtk-3-0t64\tlibgtk-3-0 (= 3.24)\n\
                      config-files\tlibayatana-appindicator3-1\t\n\
                      installed\tvim\teditor\n"
                    .to_owned(),
            })
        };
        let plan = cleanup::plan(Path::new(SYSTEM_PROGRAM), &run).unwrap();
        assert_eq!(plan.package, "phantomyard-desktop");
        assert_eq!(plan.libraries, ["libwebkit2gtk-4.1-0", "libgtk-3-0t64"]);
        let args = cleanup::command(&plan, 1000);
        assert_eq!(
            args[3..],
            [
                "sh",
                "phantomyard-desktop",
                "1000",
                "libwebkit2gtk-4.1-0",
                "libgtk-3-0t64"
            ]
        );
        assert_eq!(cleanup::plan(Path::new("/x"), &|_, _| None), None);
    }

    /// The root script itself, with stand-ins for the commands it runs.
    #[test]
    fn the_cleanup_script_spares_a_pc_someone_else_uses_it_on() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("bin");
        let log = dir.path().join("log");
        let other = dir.path().join("other");
        let tool = |name: &str, body: &str| {
            write(&bin.join(name), &format!("#!/bin/sh\n{body}\n"));
            fs::set_permissions(bin.join(name), fs::Permissions::from_mode(0o755)).unwrap();
        };
        let say = |name: &str| format!("echo {name} \"$@\" >>'{}'", log.display());
        tool("dpkg", &say("dpkg"));
        tool("apt-mark", &say("apt-mark"));
        tool(
            "getent",
            &format!(
                "echo root:x:0:0::/root:/bin/sh\necho me:x:1000:1000::/none:/bin/sh\n\
                 echo other:x:1001:1001::{}:/bin/sh",
                other.display()
            ),
        );
        let plan = cleanup::Plan {
            package: "phantomyard-desktop".into(),
            libraries: vec!["libgtk-3-0t64".into()],
        };
        let run = || {
            let args = cleanup::command(&plan, 1000);
            Command::new(&args[0])
                .args(&args[1..])
                .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
                .status()
                .unwrap()
                .code()
        };
        fs::create_dir_all(other.join(".local/share/ai.phantomyard.desktop")).unwrap();
        assert_eq!(run(), Some(cleanup::SHARED));
        assert!(!log.exists(), "nothing touched");
        // A program there may be the engine-only phantombot, or a move that
        // is not proven, was undone, or never got its menu entry.
        let theirs = HomeCopy::new(
            other.clone(),
            other.join(".local/share/ai.phantomyard.desktop"),
        );
        write(&theirs.program(), "engine");
        fs::set_permissions(theirs.program(), fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(run(), Some(cleanup::SHARED));
        let entry = other.join(".local/share/applications/Phantomyard Desktop.desktop");
        let exec = |program: &Path| format!("Exec=\"{}\" --desktop\n", program.display());
        write(
            &entry,
            &format!("[Desktop Entry]\n{}", exec(&theirs.program())),
        );
        for phase in [Phase::None, Phase::Trying, Phase::Failed] {
            let state = State {
                phase,
                ..State::default()
            };
            theirs.save(&state).unwrap();
            assert_eq!(run(), Some(cleanup::SHARED), "{phase:?}");
        }
        let state = State {
            phase: Phase::Done,
            ..State::default()
        };
        theirs.save(&state).unwrap();
        let at = theirs.program().display().to_string();
        let ours = format!("Exec=\"{at}\" --desktop");
        for not in [
            format!("Exec={SYSTEM_PROGRAM} --desktop"),
            format!("Exec={at}-old"),
            format!("Exec=\"{at}-old\" --desktop"),
            format!("Exec=\"{at}\"-old"),
            format!("Exec=\"{at}"),
            format!("Exec=/x{at}"),
            format!("Exec=env {at}"),
            format!("Hidden=true\n{ours}"),
            format!("{ours}\nHidden = true"),
            format!("{ours}\nNoDisplay=true"),
            format!("{ours}\nTryExec={SYSTEM_PROGRAM}"),
            format!("{ours}\nOnlyShowIn=KDE;"),
            format!("{ours}\nExec={SYSTEM_PROGRAM}"),
            format!("[Desktop Action new]\n{ours}"),
            format!("#{ours}"),
        ] {
            write(&entry, &format!("[Desktop Entry]\nName=x\n{not}\n"));
            assert_eq!(run(), Some(cleanup::SHARED), "{not}");
        }
        write(&entry, &format!("{ours}\n"));
        assert_eq!(run(), Some(cleanup::SHARED), "no desktop entry at all");
        assert!(!log.exists(), "still nothing touched");
        // Moved, proven and in their menu.
        for yes in [
            ours.clone(),
            format!("Exec={at}"),
            format!("{ours}\nNoDisplay=false\nTryExec={at}\n[Desktop Action x]\nExec=/x"),
        ] {
            write(&entry, &format!("[Desktop Entry]\nName=x\n{yes}\n"));
            assert_eq!(run(), Some(0), "{yes}");
            assert!(fs::read_to_string(&log).unwrap().contains("--remove"));
            fs::remove_file(&log).unwrap();
        }
        // Their home is behind a link: the entry has the real path.
        let disk = dir.path().join("disk");
        fs::rename(&other, &disk).unwrap();
        symlink(&disk, &other).unwrap();
        let real = disk.join(".local/bin/phantomyard-ai");
        write(&entry, &format!("[Desktop Entry]\n{}", exec(&real)));
        assert_eq!(run(), Some(0));
        assert_eq!(
            fs::read_to_string(&log).unwrap(),
            "apt-mark manual libgtk-3-0t64\ndpkg --remove phantomyard-desktop\n"
        );
    }

    #[test]
    fn knows_its_own_place_and_reads_a_unit() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let program = home.join(".local/bin/phantomyard-ai");
        let replaced = PathBuf::from(format!("{} (deleted)", program.display()));
        assert!(is_home_program(&program, home));
        assert!(is_home_program(&replaced, home));
        assert!(!is_home_program(Path::new(SYSTEM_PROGRAM), home));

        let unit = |line: &str| exec_start(&format!("[Service]\nType=simple\n{line}\n"));
        let quoted = crate::services::systemd::quote_arg("/home/a b/x\"y");
        assert_eq!(
            unit(&format!("ExecStart={quoted} run")),
            Some("/home/a b/x\"y".into())
        );
        assert_eq!(
            unit("ExecStart=/home/a/.local/bin/phantombot run"),
            Some("/home/a/.local/bin/phantombot".into())
        );
        assert_eq!(unit("Environment=x"), None);
    }
}
