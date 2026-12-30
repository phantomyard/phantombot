//! The app's side of having one copy of the program on a Linux PC (the rules
//! are in the engine, desktop/home_copy.rs): go on as the copy in the user's
//! folder, prove the phantom on it, add the menu entry the package will no
//! longer bring, and ask before the package goes.

use std::{
    collections::BTreeMap,
    fs, io,
    os::unix::process::CommandExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        atomic::{AtomicI64, Ordering},
        Mutex,
    },
    time::Duration,
};

use phantomyard_engine::channels::file_encrypt::sha256_hex;
use phantomyard_engine::desktop::home_copy::{
    self, cleanup, file_id, is_home_program, Enter, HomeCopy, Phase, Settled, SystemdPhantom,
};
use tauri::{AppHandle, Manager};

use crate::{diagnostics::Logger, now_ms, own_program, presence, AppState, IDENTIFIER, MAIN};

/// The manifest's entry for the one-file program (app/manifest).
pub const UPDATE_TARGET: &str = "linux-x86_64-program";
const WATCH_EVERY: Duration = Duration::from_secs(15);
/// The window has been open this long before the cleanup is asked about.
const SETTLED_IN: Duration = Duration::from_secs(60);
/// No reply of a phantom in the app is cut off by a restart nobody asked for.
const QUIET_MS: i64 = 60_000;

/// The package's own file name: this entry replaces that one in the menu, and
/// an app pinned to the dock stays pinned.
const MENU_ENTRY: &str = "Phantomyard Desktop.desktop";
const ICONS: [(&str, &[u8]); 3] = [
    ("32x32", include_bytes!("../icons/32x32.png")),
    ("128x128", include_bytes!("../icons/128x128.png")),
    ("256x256@2", include_bytes!("../icons/128x128@2x.png")),
];

/// The program to go on as once this one has closed down.
static RELAUNCH: Mutex<Option<(PathBuf, &'static str)>> = Mutex::new(None);
static LAST_TURN: AtomicI64 = AtomicI64::new(0);

fn data_home() -> Option<PathBuf> {
    // <data>/ai.phantomyard.desktop/logs
    let logs = crate::diagnostics::log_dir(IDENTIFIER)?;
    logs.parent()?.parent().map(Path::to_owned)
}

fn copy() -> Option<HomeCopy> {
    Some(HomeCopy::new(
        phantomyard_engine::paths::home(),
        data_home()?.join(IDENTIFIER),
    ))
}

/// Whether this process is the copy in the user's folder.
pub fn running() -> bool {
    is_home_program(own_program(), &phantomyard_engine::paths::home())
}

/// Before the window: go on as the copy in the user's folder, making it first
/// when needed. Comes back only when this program is the one to use.
pub fn enter(args: &[String]) {
    use tauri::utils::{config::BundleType, platform::bundle_type};
    // SAFETY: geteuid only reads this process's own id.
    let root = unsafe { libc::geteuid() } == 0;
    if cfg!(debug_assertions) || root || bundle_type() != Some(BundleType::Deb) {
        return;
    }
    let Some(copy) = copy() else { return };
    let entered = copy.enter(
        own_program(),
        phantomyard_engine::version::VERSION,
        &mut SystemdPhantom::new(&phantomyard_engine::paths::home()),
        &|name| std::env::var(name).ok(),
        &home_copy::probe,
    );
    let logger = || Logger::new(crate::diagnostics::log_dir(IDENTIFIER).as_deref());
    match entered {
        Enter::Stay(None) => {}
        Enter::Stay(Some(why)) => logger().write("I", "home-copy", &why),
        Enter::Run(program) => {
            let args = args.get(1..).unwrap_or_default();
            let failed = Command::new(&program).args(args).exec();
            let why = format!("could not go on as {}: {failed}", program.display());
            logger().write("W", "home-copy", &why);
        }
    }
}

/// Start again as `program` once the app has closed down ([`relaunch`]).
fn restart_as(app: &AppHandle, program: PathBuf) {
    let visible = window_visible(app);
    let flag = if visible {
        "--desktop"
    } else {
        presence::HIDDEN_FLAG
    };
    *RELAUNCH.lock().unwrap() = Some((program, flag));
    app.exit(0);
}

pub fn restart(app: &AppHandle) {
    restart_as(app, own_program().to_owned());
}

/// The app is about to exit: become the program [`restart_as`] named, if any.
pub fn relaunch() {
    if let Some((program, flag)) = RELAUNCH.lock().unwrap().take() {
        let failed = Command::new(&program).arg(flag).exec();
        log::error!("could not start {}: {failed}", program.display());
    }
}

pub fn turn_seen() {
    LAST_TURN.store(now_ms(), Ordering::Relaxed);
}

fn window_visible(app: &AppHandle) -> bool {
    app.get_webview_window(MAIN)
        .is_some_and(|w| w.is_visible().unwrap_or(false))
}

/// Put a downloaded, verified program in place and prove the phantom on it.
/// Blocks until that is done or undone.
pub fn install(bytes: &[u8], version: &str) -> Result<(), String> {
    let copy = copy().ok_or("no data folder")?;
    let mut phantom = SystemdPhantom::new(&phantomyard_engine::paths::home());
    let sleep = &mut std::thread::sleep;
    match copy.install(bytes, version, &home_copy::probe, &mut phantom, sleep)? {
        Settled::Undone(why) => Err(format!("{why}. The previous version is back")),
        Settled::Good | Settled::Nothing => Ok(()),
    }
}

/// The copy's work once its window is there, on a thread of its own.
pub fn start(app: &AppHandle) {
    if !running() {
        return;
    }
    let app = app.clone();
    std::thread::spawn(move || {
        let Some(copy) = copy() else { return };
        let logger = app.state::<AppState>().logger.clone();
        // Taken now: a file that is swapped later is another file.
        let started = file_id(own_program());
        if let Some(data) = data_home() {
            if let Err(e) = add_to_menu(&data, own_program()) {
                logger.write("W", "home-copy", &format!("menu entry: {e}"));
            }
        }
        let home = phantomyard_engine::paths::home();
        match copy.settle(&mut SystemdPhantom::new(&home), &mut std::thread::sleep) {
            Settled::Nothing => {}
            Settled::Good => {
                let line = format!(
                    "the app and the phantom run from {}",
                    own_program().display()
                );
                logger.write("I", "home-copy", &line);
            }
            Settled::Undone(why) => {
                logger.write("W", "home-copy", &format!("moved back: {why}"));
                if copy.system().exists() {
                    if let Some(data) = data_home() {
                        remove_from_menu(&data);
                    }
                    restart_as(&app, copy.system().to_owned());
                    return;
                }
            }
        }
        watch(&app, &copy, &logger, started);
    });
}

fn watch(app: &AppHandle, copy: &HomeCopy, logger: &Logger, mut started: Option<(u64, u64)>) {
    let mut open = Duration::ZERO;
    loop {
        std::thread::sleep(WATCH_EVERY);
        let now = file_id(own_program());
        if now.is_some() && now != started && copy.state().phase != Phase::Trying {
            replaced(app, logger, &mut started, now);
        }
        open = if window_visible(app) {
            open + WATCH_EVERY
        } else {
            Duration::ZERO
        };
        if open >= SETTLED_IN && copy.cleanup_due(now_ms()) {
            clean_up(app, copy, logger);
        }
    }
}

/// `/update` put a newer program in place while the app is open. Hidden, the
/// app restarts on it; open, it is offered like an update of its own.
fn replaced(
    app: &AppHandle,
    logger: &Logger,
    started: &mut Option<(u64, u64)>,
    now: Option<(u64, u64)>,
) {
    let Some(program) = home_copy::probe(own_program()).filter(|p| p.full) else {
        return;
    };
    let version = program.version.map(|n| n.to_string()).join(".");
    let state = app.state::<AppState>();
    let offered = {
        let mut updater = state.updater.lock().unwrap();
        let offered = updater.replaced(&version, now_ms());
        if offered {
            crate::publish_update(app, updater.state());
        }
        offered
    };
    if !offered {
        // This same version again, or an install of our own is under way.
        if !state.updater.lock().unwrap().is_installing() {
            *started = now;
        }
        return;
    }
    if !window_visible(app) && now_ms() - LAST_TURN.load(Ordering::Relaxed) > QUIET_MS {
        logger.write("I", "home-copy", &format!("restarting on {version}"));
        restart(app);
    }
}

fn clean_up(app: &AppHandle, copy: &HomeCopy, logger: &Logger) {
    let run = |program: &str, args: &[&str]| {
        let out = Command::new(program)
            .args(args)
            .env("LC_ALL", "C")
            .stdin(Stdio::null())
            .output()
            .ok()?;
        out.status
            .success()
            .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
    };
    // Asked at most once a week, whatever comes of it.
    if let Err(e) = copy.cleanup_asked(now_ms()) {
        logger.write("W", "home-copy", &format!("cleanup not asked: {e}"));
        return;
    }
    // The package takes its menu entry along: ours has to work first.
    let menu = data_home()
        .ok_or_else(|| io::Error::other("no data folder"))
        .and_then(|data| {
            add_to_menu(&data, own_program())?;
            Ok(opens(&data, own_program()))
        });
    if !matches!(menu, Ok(true)) {
        let why = match menu {
            Err(e) => e.to_string(),
            Ok(_) => "the menu entry in the user's folder does not start this copy".into(),
        };
        let line = format!("the system package stays, it has the only working menu entry: {why}");
        logger.write("W", "home-copy", &line);
        return;
    }
    let Some(plan) = cleanup::plan(copy.system(), &run).filter(|_| crate::on_path("pkexec")) else {
        logger.write("I", "home-copy", "the system copy is not a package's");
        return;
    };
    let agreed = tauri::async_runtime::block_on(crate::ask_question(
        app,
        "Phantomyard now runs from your own folder, so updates no longer need your password. \
         Remove the old copy from the system? This asks for your password one last time. \
         Your chats and settings stay.",
        "Remove old copy",
        "Not now",
    ));
    if !agreed {
        return;
    }
    // SAFETY: getuid only reads this process's own id.
    let args = cleanup::command(&plan, unsafe { libc::getuid() });
    let line = match Command::new("pkexec").args(args).output() {
        Ok(out) if out.status.success() => "the system package is removed".into(),
        Ok(out) if out.status.code() == Some(cleanup::SHARED) => {
            "the system package stays: another user on this PC needs it".into()
        }
        Ok(out) => format!(
            "the system package stays: {} {}",
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        ),
        Err(e) => format!("the system package stays: {e}"),
    };
    logger.write("I", "home-copy", &line);
}

fn menu_files(data: &Path) -> Vec<PathBuf> {
    let icon = |(size, _): &(&str, &[u8])| {
        data.join("icons/hicolor")
            .join(size)
            .join("apps/phantomyard-ai.png")
    };
    let mut files: Vec<_> = ICONS.iter().map(icon).collect();
    files.push(data.join("applications").join(MENU_ENTRY));
    files
}

/// The files [`add_to_menu`] made, by path in the data folder, with the hash of
/// what it wrote: a file that was there before, or was changed since, is the
/// user's.
type Made = BTreeMap<String, String>;

fn made_file(data: &Path) -> PathBuf {
    data.join(IDENTIFIER).join("home-copy-menu.json")
}

fn made(data: &Path) -> Made {
    fs::read(made_file(data))
        .ok()
        .and_then(|raw| serde_json::from_slice(&raw).ok())
        .unwrap_or_default()
}

/// Whole or not at all: half an entry would count as one that is there.
fn write_whole(file: &Path, bytes: &[u8]) -> io::Result<()> {
    if let Some(dir) = file.parent() {
        fs::create_dir_all(dir)?;
    }
    let mut part = file.as_os_str().to_owned();
    part.push(".part");
    let done = fs::write(&part, bytes).and_then(|()| fs::rename(&part, file));
    if done.is_err() {
        let _ = fs::remove_file(&part);
    }
    done
}

/// Only what is missing: an entry the user changed stays theirs.
fn add_to_menu(data: &Path, program: &Path) -> io::Result<()> {
    let entry = [
        "[Desktop Entry]".to_owned(),
        "Type=Application".into(),
        format!("Name={}", presence::APP_NAME),
        "Comment=Private, end-to-end encrypted chat with your phantoms.".into(),
        "Categories=Network;".into(),
        format!("Exec={} --desktop", presence::exec_token(program)),
        "Icon=phantomyard-ai".into(),
        "StartupWMClass=phantomyard-ai".into(),
        "Terminal=false\n".into(),
    ]
    .join("\n");
    let contents = ICONS
        .iter()
        .map(|(_, bytes)| *bytes)
        .chain([entry.as_bytes()]);
    let mut made = made(data);
    for (file, bytes) in menu_files(data).iter().zip(contents) {
        // A link to nowhere is the user's as well.
        if fs::symlink_metadata(file).is_ok() {
            continue;
        }
        // Noted first: a file nobody noted is never taken away.
        made.insert(menu_key(data, file), sha256_hex(bytes));
        write_whole(&made_file(data), &serde_json::to_vec_pretty(&made)?)?;
        write_whole(file, bytes)?;
    }
    Ok(())
}

fn menu_key(data: &Path, file: &Path) -> String {
    let inside = file.strip_prefix(data).unwrap_or(file);
    inside.to_string_lossy().into_owned()
}

/// Take away what [`add_to_menu`] made, as far as it is still that.
fn remove_from_menu(data: &Path) {
    let made = made(data);
    for file in menu_files(data) {
        let Some(hash) = made.get(&menu_key(data, &file)) else {
            continue;
        };
        let link = fs::symlink_metadata(&file).is_ok_and(|m| m.is_symlink());
        if !link && fs::read(&file).is_ok_and(|now| sha256_hex(&now) == *hash) {
            let _ = fs::remove_file(&file);
        }
    }
    let _ = fs::remove_file(made_file(data));
}

/// Whether the user's own menu entry shows and starts `program`. One this
/// cannot tell of counts as no: then the system package just stays.
fn opens(data: &Path, program: &Path) -> bool {
    let file = data.join("applications").join(MENU_ENTRY);
    let Ok(entry) = fs::read_to_string(file) else {
        return false;
    };
    let main = entry
        .lines()
        .map(str::trim)
        .skip_while(|l| *l != "[Desktop Entry]")
        .skip(1)
        .take_while(|l| !l.starts_with('['));
    let (mut starts, mut shows) = (false, true);
    for (key, value) in main.filter_map(|l| l.split_once('=')) {
        let value = value.trim();
        match key.trim() {
            "Exec" => {
                let rest = value
                    .strip_prefix(&presence::exec_token(program))
                    .or_else(|| value.strip_prefix(&*program.to_string_lossy()));
                starts = rest.is_some_and(|r| r.is_empty() || r.starts_with(' '));
            }
            "TryExec" => shows &= Path::new(value) == program,
            "Hidden" | "NoDisplay" => shows &= value == "false",
            "OnlyShowIn" | "NotShowIn" => shows = false,
            _ => {}
        }
    }
    starts && shows
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_menu_entry_takes_the_place_of_the_packages() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path();
        let program = Path::new("/home/a b/.local/bin/phantomyard-ai");
        add_to_menu(data, program).unwrap();
        let file = data.join("applications/Phantomyard Desktop.desktop");
        let entry = fs::read_to_string(&file).unwrap();
        assert!(
            entry.contains("\nExec=\"/home/a b/.local/bin/phantomyard-ai\" --desktop\n"),
            "{entry}"
        );
        // tauri names the package's entry after the product.
        assert_eq!(MENU_ENTRY, format!("{}.desktop", presence::APP_NAME));
        for size in ["32x32", "128x128", "256x256@2"] {
            let icon = format!("icons/hicolor/{size}/apps/phantomyard-ai.png");
            assert!(data.join(icon).exists(), "{size}");
        }

        assert!(opens(data, program));

        // All of it is ours, so all of it goes.
        remove_from_menu(data);
        assert!(menu_files(data).iter().all(|f| !f.exists()));
        assert!(!made_file(data).exists());
    }

    #[test]
    fn a_menu_entry_of_the_users_own_survives_the_way_back() {
        let program = Path::new("/home/a/.local/bin/phantomyard-ai");
        let icon = "icons/hicolor/32x32/apps/phantomyard-ai.png";
        // There before, or changed after we made it.
        for before in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let data = dir.path();
            let file = data.join("applications").join(MENU_ENTRY);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            if !before {
                add_to_menu(data, program).unwrap();
            }
            fs::write(&file, "mine").unwrap();
            add_to_menu(data, program).unwrap();
            remove_from_menu(data);
            assert_eq!(fs::read_to_string(&file).unwrap(), "mine", "{before}");
            assert!(!data.join(icon).exists(), "ours is gone");
        }
        // Not even one that says exactly what ours would.
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path();
        add_to_menu(data, program).unwrap();
        fs::remove_file(made_file(data)).unwrap();
        add_to_menu(data, program).unwrap();
        remove_from_menu(data);
        assert!(opens(data, program));
    }

    #[test]
    fn only_an_entry_that_starts_this_copy_lets_the_package_go() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path();
        let program = Path::new("/home/a/.local/bin/phantomyard-ai");
        assert!(!opens(data, program));
        // The folder cannot be made: an error, and still nothing that opens.
        fs::write(data.join("applications"), "in the way").unwrap();
        assert!(add_to_menu(data, program).is_err());
        assert!(!opens(data, program));
        fs::remove_file(data.join("applications")).unwrap();
        fs::create_dir(data.join("applications")).unwrap();

        let works = |lines: &str| {
            let entry = format!("[Desktop Entry]\nName=x\n{lines}\n");
            fs::write(data.join("applications").join(MENU_ENTRY), entry).unwrap();
            opens(data, program)
        };
        let ours = "Exec=/home/a/.local/bin/phantomyard-ai --desktop";
        assert!(works(ours));
        assert!(works("Exec=\"/home/a/.local/bin/phantomyard-ai\""));
        for not in [
            "Exec=/usr/bin/phantomyard-ai --desktop",
            "Exec=phantomyard-ai",
            "Exec=/home/a/.local/bin/phantomyard-ai-old",
            &format!("{ours}\nHidden=true"),
            &format!("{ours}\nNoDisplay=true"),
            &format!("{ours}\nTryExec=/usr/bin/phantomyard-ai"),
            &format!("{ours}\nOnlyShowIn=KDE;"),
            &format!("[Desktop Action new]\n{ours}"),
        ] {
            assert!(!works(not), "{not}");
        }
    }

    #[test]
    fn the_update_target_is_in_the_manifest_tool() {
        let tool = include_str!("../../manifest/src/lib.rs");
        assert!(tool.contains(&format!("(\"{UPDATE_TARGET}\", \"linux-x64\")")));
    }
}
