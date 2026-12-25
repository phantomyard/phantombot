//! The ported commands alone, for the contract tests where the desktop app
//! cannot be built (no GTK). Not shipped. A command that is not ported exits
//! 3 with a note on stderr.
//!
//! Item 15 (app/PLAN.md): the engine-only build is also the legacy
//! `phantombot-<tag>-<target>` payload once R9 lands, so it carries the front
//! door's launch shorthands (`-p` → `ask`, `serve` → `run`, moved into the
//! engine crate) and refuses a Desktop launch (there is no app in this build).

fn main() {
    // This is the engine-only build: `update` may replace it, unlike the
    // desktop app, which updates as a bundle.
    phantomyard_engine::build_kind::mark_engine_only();
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Some(line) = phantomyard_engine::front::desktop_refusal(&args) {
        eprintln!("{line}");
        std::process::exit(1);
    }
    let args = phantomyard_engine::front::map_launch(&args);
    match phantomyard_engine::run_native(&args) {
        Some(code) => std::process::exit(code),
        None => {
            eprintln!("phantomyard-native: not ported, the TypeScript engine runs this: {args:?}");
            std::process::exit(3);
        }
    }
}
