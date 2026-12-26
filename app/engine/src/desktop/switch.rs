//! Moving in from the PhantomChat Electron app.
//!
//! The last Electron update installs this app and leaves a switch bundle in
//! its own profile, then starts this app and quits:
//!
//!   <old profile>/phantomyard-switch/
//!     page.ndjson    the page's sign-in, chats and preferences
//!     settings.json  the desktop settings, with their API keys opened
//!     ready.json     written last: the bundle is complete
//!
//! Two steps, kept apart on purpose:
//!
//! 1. Take over, before the engine opens: copy the in-app phantoms and the
//!    settings here. The old profile is only read.
//! 2. Finish, once the page has signed in with the same key: delete the
//!    bundle (it holds that key in the clear), move the old profile into the
//!    migration backups and remove the old program. Whatever is not proven
//!    leaves the old app as it was.

use std::{
    fs, io,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use super::{read_json, seal_key, write_private, write_settings, KeyCipher};
use crate::migrate::{
    detect::{Roots, APP_DIR},
    handover::{
        backup_profile, collect_file_hash, phantomchat_executable_rel, phantomchat_installs,
        DECISION_MODEL_FILE, EMBEDDINGS_FILE, VOICE_MODELS_FILE,
    },
};

const BUNDLE_DIR: &str = "phantomyard-switch";
const READY_FILE: &str = "ready.json";
const PAGE_FILE: &str = "page.ndjson";
const SETTINGS_FILE: &str = "settings.json";
/// In this app's data dir while a switch is taken over but not finished.
const TAKEN_FILE: &str = "switch-taken.json";
const VERSION: u32 = 1;
/// One [`Switch::read_page`] answer at most.
const PAGE_CHUNK: u64 = 4 * 1024 * 1024;
/// How long [`Switch::finish`] waits for the old app to quit.
const QUIT_WAIT: Duration = Duration::from_secs(30);

/// Settings that hold no key: copied as they are.
const PLAIN_FILES: [&str; 5] = [
    "update-settings.json",
    "permissions.json",
    "presence-settings.json",
    "platform-models-adopted.json",
    "local-tools/local-access.json",
];

/// `ready.json`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Ready {
    version: u32,
    /// Names this bundle: a later attempt has another id.
    pub id: String,
    /// Who the page has to be signed in as before anything is removed.
    pub npub: String,
    /// The old program: its install dir, `.app` or AppImage file.
    #[serde(default)]
    program: Option<PathBuf>,
}

/// `switch-taken.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Taken {
    id: String,
    /// The old store as it was copied. A store that changed since was used
    /// again, and the copy here is no longer all of it.
    store: Option<String>,
    /// The copy is checked but not in its place yet: nothing is taken over.
    #[serde(default)]
    placing: bool,
    /// Why the old app has to stay, if it has to.
    #[serde(default)]
    keep: Vec<String>,
}

/// What [`Switch::finish`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Finished {
    /// The old profile is in `backup`. `left` is what could not be removed.
    Done { backup: PathBuf, left: Vec<PathBuf> },
    /// The old app stays, and why.
    Kept(Vec<String>),
}

pub struct Switch {
    roots: Roots,
    profile: PathBuf,
    data_dir: PathBuf,
    quit_wait: Duration,
}

impl Switch {
    /// `data_dir` is this app's data dir.
    pub fn new(roots: Roots, data_dir: PathBuf) -> Self {
        Self {
            profile: roots.phantomchat_user_data_dir(),
            roots,
            data_dir,
            quit_wait: QUIT_WAIT,
        }
    }

    fn bundle(&self) -> PathBuf {
        self.profile.join(BUNDLE_DIR)
    }

    /// The bundle waiting for this app, if there is one.
    pub fn pending(&self) -> Option<Ready> {
        let raw = read_json(&self.bundle().join(READY_FILE))?;
        let ready: Ready = serde_json::from_value(raw).ok()?;
        (ready.version == VERSION && !ready.id.is_empty() && !ready.npub.is_empty())
            .then_some(ready)
    }

    /// Copies the settings the shell reads while it starts. A file this app
    /// already has is kept.
    pub fn take_settings(&self) -> io::Result<()> {
        if self.pending().is_none() {
            return Ok(());
        }
        for name in PLAIN_FILES {
            let (from, to) = (self.profile.join(name), self.data_dir.join(name));
            if from.is_file() && !to.exists() {
                if let Some(dir) = to.parent() {
                    fs::create_dir_all(dir)?;
                }
                write_private(&to, &fs::read(&from)?)?;
            }
        }
        Ok(())
    }

    /// Copies the in-app phantoms and the settings with keys. Runs before the
    /// engine opens its root; an error must keep the engine closed, or it
    /// would start an empty store where the old one belongs. Safe to repeat.
    pub fn take_store(&self, cipher: &dyn KeyCipher) -> Result<(), String> {
        let Some(ready) = self.pending() else {
            return Ok(());
        };
        let root = self.data_dir.join(APP_DIR);
        let taken = self.taken();
        if let Some(mut taken) = taken.clone().filter(|taken| taken.id == ready.id) {
            // `placing` with a root: stopped right after the copy got its place.
            if !taken.placing || root.exists() {
                if taken.placing {
                    taken.placing = false;
                    self.write_taken(&taken)?;
                }
                return Ok(());
            }
        }
        let mut keep = self.take_keys(cipher)?;
        let from = self.profile.join(APP_DIR);
        // Phantoms made or used in this app are never replaced. Only the copy
        // an unfinished switch left here, still as it was, is not one of those.
        let own = has_personas(&root) && {
            let copied = taken.and_then(|taken| taken.store);
            let now = tree_digest(&root)
                .map_err(|e| format!("could not check the phantoms in this app: {e}"))?;
            copied != Some(now)
        };
        if own && has_personas(&from) {
            keep.push("both apps have their own in-app phantoms".to_owned());
        } else if !own && from.is_dir() {
            let copy = self.data_dir.join(format!("{APP_DIR}.switch"));
            let failed = |e: io::Error| format!("could not take over the in-app phantoms: {e}");
            if copy.exists() {
                fs::remove_dir_all(&copy).map_err(failed)?;
            }
            copy_tree(&from, &copy).map_err(failed)?;
            let digest = tree_digest(&from).map_err(failed)?;
            if tree_digest(&copy).map_err(failed)? != digest {
                return Err("the copy of the in-app phantoms does not match".to_owned());
            }
            if root.exists() {
                fs::rename(
                    &root,
                    free_name(&self.data_dir, &format!("{APP_DIR}.before-switch")),
                )
                .map_err(failed)?;
            }
            // Recorded before and after: a copy that did not get its place
            // must not count as taken over, and one that did must not look
            // like phantoms made here.
            let mut taken = Taken {
                id: ready.id,
                store: Some(digest),
                placing: true,
                keep,
            };
            self.write_taken(&taken)?;
            fs::rename(&copy, &root).map_err(failed)?;
            taken.placing = false;
            return self.write_taken(&taken);
        }
        self.write_taken(&Taken {
            id: ready.id,
            store: None,
            placing: false,
            keep,
        })
    }

    fn write_taken(&self, taken: &Taken) -> Result<(), String> {
        write_settings(&self.data_dir.join(TAKEN_FILE), taken)
            .map_err(|e| format!("could not record the switch: {e}"))
    }

    fn taken(&self) -> Option<Taken> {
        serde_json::from_value(read_json(&self.data_dir.join(TAKEN_FILE))?).ok()
    }

    /// Stores the old app's API keys under this app's own key. Returns what
    /// could not be moved.
    fn take_keys(&self, cipher: &dyn KeyCipher) -> Result<Vec<String>, String> {
        let mut keep = Vec::new();
        let Some(settings) = read_json(&self.bundle().join(SETTINGS_FILE)) else {
            return Ok(vec!["the desktop settings could not be read".to_owned()]);
        };
        for problem in settings["problems"].as_array().into_iter().flatten() {
            keep.extend(problem.as_str().map(str::to_owned));
        }
        let failed = |name: &str, e: io::Error| format!("could not save {name}: {e}");
        for (field, name) in [
            ("decisionModel", DECISION_MODEL_FILE),
            ("embeddings", EMBEDDINGS_FILE),
        ] {
            let file = self.data_dir.join(name);
            let mut setting = settings[field].clone();
            if !setting.is_object() {
                continue;
            }
            if file.exists() {
                // Perhaps from an earlier try that could not store the key.
                let stored = read_json(&file).is_some_and(|here| here["key"].is_string());
                if setting["key"].is_string() && !stored {
                    keep.push(format!("the key in {name} was not moved"));
                }
                continue;
            }
            if let Some(key) = setting["key"].as_str().map(str::to_owned) {
                match seal_key(cipher, &key) {
                    Some(sealed) => setting["key"] = sealed.into(),
                    None => {
                        setting.as_object_mut().map(|s| s.remove("key"));
                        keep.push(format!("this computer could not store the key in {name}"));
                    }
                }
            }
            write_settings(&file, &setting).map_err(|e| failed(name, e))?;
        }
        let file = self.data_dir.join(VOICE_MODELS_FILE);
        if settings["voiceModels"].is_object() && !file.exists() {
            match cipher.encrypt(&settings["voiceModels"].to_string()) {
                Ok(sealed) => {
                    write_private(&file, &sealed).map_err(|e| failed(VOICE_MODELS_FILE, e))?
                }
                Err(_) => keep.push("this computer could not store the voice settings".to_owned()),
            }
        }
        Ok(keep)
    }

    /// The page's part of the bundle from `offset`; empty at its end.
    pub fn read_page(&self, offset: u64) -> io::Result<Vec<u8>> {
        use io::{Read, Seek};
        let mut file = fs::File::open(self.bundle().join(PAGE_FILE))?;
        file.seek(io::SeekFrom::Start(offset))?;
        let mut bytes = Vec::new();
        file.take(PAGE_CHUNK).read_to_end(&mut bytes)?;
        Ok(bytes)
    }

    /// The page will not take this bundle: delete it, it holds a key in the
    /// clear. The old app stays and works as before.
    pub fn decline(&self) -> io::Result<()> {
        remove_dir(&self.bundle())
    }

    /// The page is signed in as `npub` with the chats of bundle `id`.
    /// Blocking: it waits for the old app to quit.
    pub fn finish(
        &self,
        id: &str,
        npub: &str,
        stamp: &str,
        created: &str,
    ) -> Result<Finished, String> {
        let ready = self.pending().ok_or("no switch is waiting")?;
        if ready.id != id || ready.npub != npub {
            return Err("this is not the account that was moved".to_owned());
        }
        let taken = self
            .taken()
            .filter(|taken| taken.id == id && !taken.placing)
            .ok_or("the in-app phantoms were not taken over yet")?;
        let bundle = self.bundle();
        // The sign-in is safe here now, so its open copy goes first.
        for name in [PAGE_FILE, SETTINGS_FILE] {
            remove_file(&bundle.join(name)).map_err(|e| format!("could not delete {name}: {e}"))?;
        }
        let mut keep = taken.keep;
        let store = self.profile.join(APP_DIR);
        let now = store
            .is_dir()
            .then(|| tree_digest(&store))
            .transpose()
            .map_err(|e| format!("could not check the old app: {e}"))?;
        if keep.is_empty() && now != taken.store {
            keep.push("the old app was used again after the move".to_owned());
        }
        if keep.is_empty() && !self.old_app_quit() {
            keep.push("the old app is still open".to_owned());
            // Not final: the next start tries again.
            return Ok(Finished::Kept(keep));
        }
        remove_dir(&bundle).map_err(|e| format!("could not delete the switch files: {e}"))?;
        if !keep.is_empty() {
            return Ok(Finished::Kept(keep));
        }
        let programs = self.programs(&ready);
        let backup = self.retire_profile(stamp, created)?;
        let left = programs
            .into_iter()
            .filter(|program| !remove_program(program))
            .collect();
        let _ = remove_file(&self.data_dir.join(TAKEN_FILE));
        Ok(Finished::Done { backup, left })
    }

    /// The old profile goes into the migration backups: a move when it is the
    /// same disk, else a verified copy first.
    fn retire_profile(&self, stamp: &str, created: &str) -> Result<PathBuf, String> {
        let backups = crate::migrate::backup::migrate_backups_root(&self.roots);
        let failed = |e: io::Error| format!("could not put the old profile away: {e}");
        fs::create_dir_all(&backups).map_err(failed)?;
        let dir = free_name(&backups, &format!("migrate-{stamp}-phantomchat-profile"));
        if fs::rename(&self.profile, &dir).is_ok() {
            return Ok(dir);
        }
        let copy = backup_profile(&self.profile, &backups, stamp, created)
            .map_err(|e| format!("could not put the old profile away: {e}"))?;
        remove_dir(&self.profile).map_err(failed)?;
        Ok(copy.dir)
    }

    /// The old program, wherever it is, only if it really is one.
    fn programs(&self, ready: &Ready) -> Vec<PathBuf> {
        let mut found = phantomchat_installs(&self.roots);
        if let Some(program) = &ready.program {
            let install = program.join(phantomchat_executable_rel()).is_file();
            if (install || is_old_appimage(program)) && !found.contains(program) {
                found.push(program.clone());
            }
        }
        found
    }

    fn old_app_quit(&self) -> bool {
        let start = Instant::now();
        while old_app_runs(&self.profile) {
            if start.elapsed() >= self.quit_wait {
                return false;
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        true
    }
}

/// The stamp and time a backup made now is named after.
pub fn backup_names() -> (String, String) {
    crate::migrate::cli::stamp_and_created(std::time::SystemTime::now())
}

/// The page's view of a [`Finished`].
pub fn finished_json(finished: &Finished) -> Value {
    match finished {
        Finished::Done { left, .. } => json!({
            "removed": true,
            "left": left.iter().map(|p| p.display().to_string()).collect::<Vec<_>>(),
        }),
        Finished::Kept(reasons) => json!({"removed": false, "reasons": reasons}),
    }
}

fn has_personas(root: &Path) -> bool {
    let personas = root.join("data").join(APP_DIR).join("personas");
    fs::read_dir(personas).is_ok_and(|mut entries| entries.next().is_some())
}

/// Chromium's own single-instance mark in the profile.
#[cfg(unix)]
fn old_app_runs(profile: &Path) -> bool {
    // A link to `<host>-<pid>`; a crash leaves it behind.
    fs::read_link(profile.join("SingletonLock"))
        .ok()
        .and_then(|link| link.to_str()?.rsplit_once('-')?.1.parse().ok())
        .is_some_and(crate::liveness::is_alive)
}

/// Chromium's own single-instance mark in the profile.
#[cfg(windows)]
fn old_app_runs(profile: &Path) -> bool {
    // Held open without sharing and deleted with its last handle.
    let file = profile.join("lockfile");
    file.exists() && fs::File::open(file).is_err()
}

/// An AppImage named after the old app: the file the user put somewhere.
fn is_old_appimage(file: &Path) -> bool {
    use io::Read;
    let named = file
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|name| {
            let name = name.to_ascii_lowercase();
            name.contains("phantomchat") && name.ends_with(".appimage")
        });
    let mut head = [0u8; 11];
    named
        && fs::symlink_metadata(file).is_ok_and(|m| m.is_file())
        && fs::File::open(file).is_ok_and(|mut f| f.read_exact(&mut head).is_ok())
        && head.starts_with(b"\x7fELF")
        && head.ends_with(b"AI\x02")
}

/// True when it is gone.
fn remove_program(program: &Path) -> bool {
    if program.is_file() {
        return fs::remove_file(program).is_ok();
    }
    #[cfg(windows)]
    run_uninstaller(program);
    remove_dir(program).is_ok()
}

/// The old app's own uninstaller also takes its shortcut and its entry in the
/// installed apps list. `_?=` keeps it in place, so waiting for it works.
#[cfg(windows)]
fn run_uninstaller(dir: &Path) {
    use std::os::windows::process::CommandExt;
    let uninstaller = fs::read_dir(dir)
        .ok()
        .into_iter()
        .flatten()
        .flatten()
        .find(|entry| {
            let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
            name.starts_with("uninstall") && name.ends_with(".exe")
        });
    if let Some(uninstaller) = uninstaller {
        let _ = std::process::Command::new(uninstaller.path())
            .raw_arg(format!("/S _?={}", dir.display()))
            .status();
    }
}

fn free_name(dir: &Path, name: &str) -> PathBuf {
    let mut path = dir.join(name);
    let mut n = 2;
    while path.exists() {
        path = dir.join(format!("{name}-{n}"));
        n += 1;
    }
    path
}

fn remove_file(file: &Path) -> io::Result<()> {
    match fs::remove_file(file) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

fn remove_dir(dir: &Path) -> io::Result<()> {
    match fs::remove_dir_all(dir) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

/// Copies files, folders with their modes, and links as links. Sockets and
/// pipes belong to a process that is gone.
fn copy_tree(from: &Path, to: &Path) -> io::Result<()> {
    fs::create_dir_all(to)?;
    for entry in fs::read_dir(from)? {
        let entry = entry?;
        let (source, dest) = (entry.path(), to.join(entry.file_name()));
        let kind = entry.file_type()?;
        if kind.is_dir() {
            copy_tree(&source, &dest)?;
        } else if kind.is_symlink() {
            copy_link(&source, &dest)?;
        } else if kind.is_file() {
            fs::copy(&source, &dest)?;
        }
    }
    // Last: a read-only folder could not be filled.
    #[cfg(unix)]
    fs::set_permissions(to, fs::metadata(from)?.permissions())?;
    Ok(())
}

#[cfg(unix)]
fn copy_link(source: &Path, dest: &Path) -> io::Result<()> {
    std::os::unix::fs::symlink(fs::read_link(source)?, dest)
}

#[cfg(not(unix))]
fn copy_link(source: &Path, _dest: &Path) -> io::Result<()> {
    Err(io::Error::other(format!("{} is a link", source.display())))
}

/// One digest over every name, file content and link target below `root`.
fn tree_digest(root: &Path) -> io::Result<String> {
    fn walk(dir: &Path, rel: &str, lines: &mut Vec<String>) -> io::Result<()> {
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let path = entry.path();
            let rel = format!("{rel}/{}", entry.file_name().to_string_lossy());
            let kind = entry.file_type()?;
            if kind.is_dir() {
                lines.push(format!("d {rel}"));
                walk(&path, &rel, lines)?;
            } else if kind.is_symlink() {
                lines.push(format!("l {rel} {}", fs::read_link(&path)?.display()));
            } else if kind.is_file() {
                lines.push(format!("f {rel} {}", collect_file_hash(&path)?));
            }
        }
        Ok(())
    }
    let mut lines = Vec::new();
    walk(root, "", &mut lines)?;
    lines.sort();
    Ok(format!("{:x}", Sha256::digest(lines.join("\n"))))
}

#[cfg(test)]
mod tests {
    use super::super::cipher::AppKeyCipher;
    use super::*;

    const NPUB: &str = "npub1me";

    struct Old {
        dir: tempfile::TempDir,
        switch: Switch,
    }

    fn write(file: &Path, text: &str) {
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(file, text).unwrap();
    }

    fn cipher() -> AppKeyCipher {
        AppKeyCipher::new(Some(&[5; 32]))
    }

    /// An old app with one phantom, settings and a complete bundle.
    fn old() -> Old {
        let dir = tempfile::tempdir().unwrap();
        let roots = Roots::under(dir.path());
        let data_dir = roots.desktop_app_data_dir.clone();
        fs::create_dir_all(&data_dir).unwrap();
        let mut switch = Switch::new(roots, data_dir);
        switch.quit_wait = Duration::ZERO;
        let old = Old { dir, switch };
        let profile = old.profile();
        write(
            &profile.join("phantombot/data/phantombot/personas/ada/SOUL.md"),
            "ada",
        );
        write(
            &profile.join("update-settings.json"),
            r#"{"channel":"preview"}"#,
        );
        write(&profile.join("Cookies"), "x");
        old.bundle("one");
        old
    }

    impl Old {
        fn profile(&self) -> PathBuf {
            self.switch.profile.clone()
        }
        fn bundle(&self, id: &str) {
            let bundle = self.switch.bundle();
            write(&bundle.join(PAGE_FILE), "page");
            let settings = json!({
                "problems": [],
                "decisionModel": {"enabled": true, "provider": "openrouter", "model": "m", "key": "sk-1"},
                "voiceModels": {"voices": {"ada": "v1"}},
            });
            write(&bundle.join(SETTINGS_FILE), &settings.to_string());
            let program = self.dir.path().join("opt/PhantomChat");
            write(&program.join(phantomchat_executable_rel()), "elf");
            let ready = json!({"version": 1, "id": id, "npub": NPUB, "program": program});
            write(&bundle.join(READY_FILE), &ready.to_string());
        }
        fn here(&self, name: &str) -> PathBuf {
            self.switch.data_dir.join(name)
        }
        fn take(&self) {
            self.switch.take_settings().unwrap();
            self.switch.take_store(&cipher()).unwrap();
        }
        fn finish(&self, id: &str) -> Finished {
            self.switch.finish(id, NPUB, "s", "c").unwrap()
        }
    }

    const ADA: &str = "phantombot/data/phantombot/personas/ada/SOUL.md";

    #[test]
    fn nothing_happens_without_a_complete_bundle() {
        let old = old();
        fs::remove_file(old.switch.bundle().join(READY_FILE)).unwrap();
        assert_eq!(old.switch.pending(), None);
        old.take();
        assert!(fs::read_dir(&old.switch.data_dir).unwrap().next().is_none());
        assert!(old.switch.finish("one", NPUB, "s", "c").is_err());
        assert!(old.profile().exists());
    }

    #[test]
    fn takes_over_first_and_removes_only_when_finished() {
        let old = old();
        old.take();
        assert_eq!(fs::read_to_string(old.here(ADA)).unwrap(), "ada");
        assert!(old.here("update-settings.json").exists());
        let model = fs::read_to_string(old.here(DECISION_MODEL_FILE)).unwrap();
        assert!(!model.contains("sk-1"));
        let sealed = read_json(&old.here(DECISION_MODEL_FILE)).unwrap();
        let key = super::super::open_key(&cipher(), sealed["key"].as_str());
        assert_eq!(key.as_deref(), Some("sk-1"));
        let voice = cipher().decrypt(&fs::read(old.here(VOICE_MODELS_FILE)).unwrap());
        assert!(voice.unwrap().contains("v1"));
        // The old app is untouched so far.
        assert!(old.profile().join(ADA).exists());

        // The phantoms live on here before the page is done.
        write(&old.here(ADA), "ada, later");
        old.take();
        let Finished::Done { backup, left } = old.finish("one") else {
            panic!("kept");
        };
        assert!(left.is_empty());
        assert!(!old.profile().exists());
        assert!(!old.dir.path().join("opt/PhantomChat").exists());
        assert!(backup.join("Cookies").exists());
        assert!(
            !backup.join(BUNDLE_DIR).exists(),
            "the open key must not be kept"
        );
        assert_eq!(fs::read_to_string(old.here(ADA)).unwrap(), "ada, later");
        assert!(!old.here(TAKEN_FILE).exists());
    }

    #[test]
    fn another_account_removes_nothing() {
        let old = old();
        old.take();
        assert!(old.switch.finish("one", "npub1other", "s", "c").is_err());
        assert!(old.switch.finish("two", NPUB, "s", "c").is_err());
        assert!(old.switch.bundle().join(PAGE_FILE).exists());
    }

    #[test]
    fn an_old_app_used_again_stays() {
        let old = old();
        old.take();
        write(&old.profile().join("phantombot/data/new"), "x");
        assert!(matches!(old.finish("one"), Finished::Kept(_)));
        assert!(old.profile().join(ADA).exists());
        assert!(!old.switch.bundle().exists());
    }

    #[test]
    fn a_store_never_taken_over_keeps_the_old_app() {
        let old = old();
        assert!(old.switch.finish("one", NPUB, "s", "c").is_err());
        assert!(old.profile().join(ADA).exists());
        assert!(old.switch.bundle().join(PAGE_FILE).exists());
    }

    #[test]
    fn phantoms_made_here_are_not_replaced() {
        let old = old();
        write(
            &old.here("phantombot/data/phantombot/personas/bob/SOUL.md"),
            "bob",
        );
        old.take();
        assert!(!old.here(ADA).exists());
        assert!(matches!(old.finish("one"), Finished::Kept(_)));
        assert!(old.profile().join(ADA).exists());
    }

    #[test]
    fn a_second_attempt_takes_the_newer_store() {
        let old = old();
        old.take();
        old.switch.decline().unwrap();
        write(&old.profile().join(ADA), "ada, newer");
        old.bundle("two");
        old.take();
        assert_eq!(fs::read_to_string(old.here(ADA)).unwrap(), "ada, newer");
        assert!(old.here("phantombot.before-switch").exists());
        assert!(matches!(old.finish("two"), Finished::Done { .. }));
    }

    #[test]
    fn a_second_attempt_keeps_phantoms_used_here_since() {
        let old = old();
        old.take();
        old.switch.decline().unwrap();
        let bob = "phantombot/data/phantombot/personas/bob/SOUL.md";
        write(&old.here(bob), "bob");
        old.bundle("two");
        old.take();
        assert_eq!(fs::read_to_string(old.here(bob)).unwrap(), "bob");
        assert!(!old.here("phantombot.before-switch").exists());
        assert!(matches!(old.finish("two"), Finished::Kept(_)));
        assert!(old.profile().join(ADA).exists());
    }

    #[test]
    fn a_copy_that_got_no_place_is_not_taken_over() {
        let old = old();
        old.take();
        // As a failed rename leaves it.
        let mut taken = old.switch.taken().unwrap();
        taken.placing = true;
        old.switch.write_taken(&taken).unwrap();
        fs::rename(old.here(APP_DIR), old.here("phantombot.switch")).unwrap();
        assert!(old.switch.finish("one", NPUB, "s", "c").is_err());
        assert!(old.profile().join(ADA).exists());
        assert!(old.switch.bundle().join(PAGE_FILE).exists());
        // The next start does it again, and then it counts.
        old.take();
        assert!(old.here(ADA).exists());
        assert!(matches!(old.finish("one"), Finished::Done { .. }));
    }

    #[test]
    fn stopped_right_after_placing_is_taken_over() {
        let old = old();
        old.take();
        let mut taken = old.switch.taken().unwrap();
        taken.placing = true;
        old.switch.write_taken(&taken).unwrap();
        old.take();
        assert!(!old.here("phantombot.before-switch").exists());
        assert!(matches!(old.finish("one"), Finished::Done { .. }));
    }

    #[test]
    fn no_keystore_keeps_the_old_app_and_its_keys() {
        let old = old();
        old.switch.take_store(&AppKeyCipher::new(None)).unwrap();
        let model = fs::read_to_string(old.here(DECISION_MODEL_FILE)).unwrap();
        assert!(!model.contains("sk-1"));
        // Nor does a second try forget it.
        fs::remove_file(old.here(TAKEN_FILE)).unwrap();
        fs::remove_dir_all(old.here(APP_DIR)).unwrap();
        old.take();
        assert!(matches!(old.finish("one"), Finished::Kept(_)));
        assert!(old.profile().exists());
    }

    #[cfg(unix)]
    #[test]
    fn waits_for_the_old_app_and_tries_again() {
        let old = old();
        old.take();
        let lock = old.profile().join("SingletonLock");
        std::os::unix::fs::symlink(format!("my-host-{}", std::process::id()), &lock).unwrap();
        assert!(matches!(old.finish("one"), Finished::Kept(_)));
        assert!(old.switch.pending().is_some());
        assert!(!old.switch.bundle().join(PAGE_FILE).exists());
        fs::remove_file(&lock).unwrap();
        std::os::unix::fs::symlink("my-host-999999999", &lock).unwrap();
        assert!(matches!(old.finish("one"), Finished::Done { .. }));
    }

    #[test]
    fn reads_the_page_in_pieces() {
        let old = old();
        assert_eq!(old.switch.read_page(0).unwrap(), b"page");
        assert_eq!(old.switch.read_page(2).unwrap(), b"ge");
        assert!(old.switch.read_page(4).unwrap().is_empty());
    }

    #[test]
    fn only_a_real_old_appimage_counts() {
        let dir = tempfile::tempdir().unwrap();
        let image = dir.path().join("PhantomChat-1.1.157.AppImage");
        fs::write(&image, b"\x7fELF\x02\x01\x01\x00AI\x02rest").unwrap();
        assert!(is_old_appimage(&image));
        let other = dir.path().join("notes.AppImage");
        fs::copy(&image, &other).unwrap();
        assert!(!is_old_appimage(&other));
        fs::write(&image, "just text here").unwrap();
        assert!(!is_old_appimage(&image));
    }
}
