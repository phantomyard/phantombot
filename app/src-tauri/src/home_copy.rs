//! The app's side of having one copy of the program on a Linux PC (the rules
//! are in the engine, desktop/home_copy.rs): go on as the copy in the user's
//! folder, prove the phantom on it, add the menu entry the package will no
//! longer bring, and ask before the package goes.

use std::{
    fs, io,
    os::unix::{fs::MetadataExt, process::CommandExt},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        atomic::{AtomicI64, Ordering},
        Mutex,
    },
    time::Duration,
};

use phantomyard_engine::desktop::home_copy::{
    self, cleanup, is_home_program, Enter, HomeCopy, Phase, Settled, SystemdPhantom,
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
    copy.place(bytes, version, &home_copy::probe)?;
    let mut phantom = SystemdPhantom::new(&phantomyard_engine::paths::home());
    match copy.settle(&mut phantom, &mut std::thread::sleep) {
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

fn file_id(path: &Path) -> Option<(u64, u64)> {
    fs::metadata(path).ok().map(|m| (m.dev(), m.ino()))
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
    for (file, bytes) in menu_files(data).iter().zip(contents) {
        if file.exists() {
            continue;
        }
        fs::create_dir_all(file.parent().unwrap_or(data))?;
        fs::write(file, bytes)?;
    }
    Ok(())
}

fn remove_from_menu(data: &Path) {
    for file in menu_files(data) {
        let _ = fs::remove_file(file);
    }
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

        fs::write(&file, "mine").unwrap();
        add_to_menu(data, program).unwrap();
        assert_eq!(fs::read_to_string(&file).unwrap(), "mine");
        remove_from_menu(data);
        assert!(!file.exists());
    }

    #[test]
    fn the_update_target_is_in_the_manifest_tool() {
        let tool = include_str!("../../manifest/src/lib.rs");
        assert!(tool.contains(&format!("(\"{UPDATE_TARGET}\", \"linux-x64\")")));
    }
}
