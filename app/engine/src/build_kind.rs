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
//! The desktop app is the default: its front door calls [`crate::run_native`]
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn marking_the_process_makes_it_the_engine_only_build() {
        mark_engine_only();
        assert!(is_engine_only());
    }
}
