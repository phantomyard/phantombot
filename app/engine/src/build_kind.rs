//! Which program this engine code runs in: the desktop app or the
//! engine-only build (item 15, point 2).
//!
//! The same engine serves both programs: `phantomyard-ai` (app/src-tauri,
//! shipped in the desktop bundle) and the engine-only build published under
//! the legacy `phantombot-<tag>-<target>` name (a release build of the
//! `phantomyard-native` bin). The update flow must know which one is running:
//! the engine-only build may replace itself, while the desktop app updates as
//! a whole bundle through its own updater and must refuse an engine-only
//! payload (it has no desktop in it).
//!
//! The desktop app is the default: its front door calls [`crate::run_cli`]
//! without marking anything. The engine-only program's `main` marks itself
//! with [`mark_engine_only`] before anything else runs, so a build that
//! forgets to mark itself refuses to update instead of overwriting the app.

use std::sync::atomic::{AtomicBool, Ordering};

/// Set once by the engine-only program's `main`; nothing else writes it.
static ENGINE_ONLY: AtomicBool = AtomicBool::new(false);

/// Marks this process as the engine-only build. Called first thing by
/// `phantomyard-native`'s `main`.
pub fn mark_engine_only() {
    ENGINE_ONLY.store(true, Ordering::Relaxed);
}

/// True in the engine-only build; false in the desktop app.
pub fn is_engine_only() -> bool {
    ENGINE_ONLY.load(Ordering::Relaxed)
}

/// True for the desktop app where only its own updater can replace it: a
/// bundle or a system package. The app's copy in the user's own folder
/// (Linux, `desktop::home_copy`) is one file and replaces itself like the
/// engine-only build does, but only ever with the full program.
pub fn updates_as_bundle() -> bool {
    !is_engine_only() && !is_home_copy()
}

/// Whether this is the full program in the user's own folder.
pub fn is_home_copy() -> bool {
    #[cfg(target_os = "linux")]
    {
        !is_engine_only()
            && std::env::current_exe().is_ok_and(|exe| {
                crate::desktop::home_copy::is_home_program(&exe, &crate::paths::home())
            })
    }
    #[cfg(not(target_os = "linux"))]
    {
        false
    }
}

/// The release file this build replaces itself with, for its platform's
/// `target` (`None`: there is none, e.g. the app on Linux ARM).
pub fn update_target(target: &str) -> Option<&str> {
    if !is_home_copy() {
        return Some(target);
    }
    (target == "linux-x64").then_some(crate::update::releases::DESKTOP_LINUX_TARGET)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn marking_the_process_makes_it_the_engine_only_build() {
        mark_engine_only();
        assert!(is_engine_only());
    }
}
