//! The ported commands alone, for the contract tests where the desktop app
//! cannot be built (no GTK). Not shipped. A command that is not ported exits
//! 3 with a note on stderr.

fn main() {
    // This is the engine-only build: `update` may replace it, unlike the
    // desktop app, which updates as a bundle.
    phantomyard_engine::build_kind::mark_engine_only();
    let args: Vec<String> = std::env::args().skip(1).collect();
    match phantomyard_engine::run_native(&args) {
        Some(code) => std::process::exit(code),
        None => {
            eprintln!("phantomyard-native: not ported, the TypeScript engine runs this: {args:?}");
            std::process::exit(3);
        }
    }
}
