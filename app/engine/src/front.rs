//! The front door's launch shorthands and its Desktop refusal (item 15,
//! point 3).
//!
//! `phantomyard-ai -p "<prompt>"` is one headless answer (`ask`) and
//! `phantomyard-ai serve` runs the phantom as a service (`run`): the desktop
//! app's own spelling (`src-tauri/src/front.rs`, S1 in app/PLAN.md). The
//! engine-only build published under the legacy `phantombot` name has no
//! desktop front door at all, so the mapping lives here once and both builds
//! call it: [`map_launch`] for the shorthand, [`desktop_refusal`] for the
//! flags only the desktop app can honour.

use phantomyard_ai_console::is_desktop_run;

/// `-p`/`--print` → `ask`, `serve` → `run`; everything else passes through
/// untouched. Only the leading argument is a launch shorthand: a `-p` or
/// `--desktop` inside a prompt or message is data.
pub fn map_launch(args: &[String]) -> Vec<String> {
    let (command, rest) = match args.first().map(String::as_str) {
        Some("-p" | "--print") => ("ask", &args[1..]),
        Some("serve") => ("run", &args[1..]),
        _ => return args.to_vec(),
    };
    let mut mapped = Vec::with_capacity(rest.len() + 1);
    mapped.push(command.to_string());
    mapped.extend(rest.iter().cloned());
    mapped
}

/// True for a Desktop launch: every argument is a desktop flag (`--desktop`,
/// `--hidden`), exactly what shortcuts and autostart pass. Shared with the
/// Windows console launcher through `phantomyard_ai_console::is_desktop_run`,
/// so the two builds can never disagree on what is a Desktop run.
pub fn asks_for_desktop(args: &[String]) -> bool {
    is_desktop_run(args)
}

/// What the engine-only build answers for a Desktop launch instead of
/// starting anything: there is no app to open in this build.
pub const NO_DESKTOP: &str = "this is the engine-only build, without Phantomyard Desktop: \
--desktop and --hidden open the app, which ships in the desktop bundle only. \
Install the desktop app from the release page, or run the phantombot command directly.";

/// `Some(line)` when this launch asked for the desktop app this build does
/// not carry; `None` when it is an ordinary command.
pub fn desktop_refusal(args: &[String]) -> Option<&'static str> {
    asks_for_desktop(args).then_some(NO_DESKTOP)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn a(args: &[&str]) -> Vec<String> {
        args.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn launch_shorthands_map_onto_phantombot_commands() {
        assert_eq!(map_launch(&a(&["-p", "hi there"])), a(&["ask", "hi there"]));
        assert_eq!(
            map_launch(&a(&["--print", "hi", "--persona", "kai"])),
            a(&["ask", "hi", "--persona", "kai"])
        );
        // A piped prompt is ask's to read (src/cli/ask.ts promptSource).
        assert_eq!(map_launch(&a(&["-p"])), a(&["ask"]));
        assert_eq!(
            map_launch(&a(&["-p", "--persona", "kai", "-"])),
            a(&["ask", "--persona", "kai", "-"])
        );
        assert_eq!(map_launch(&a(&["serve"])), a(&["run"]));
        assert_eq!(
            map_launch(&a(&["serve", "--persona", "kai"])),
            a(&["run", "--persona", "kai"])
        );
        assert_eq!(
            map_launch(&a(&["-p", "--", "--hidden"])),
            a(&["ask", "--", "--hidden"])
        );
    }

    #[test]
    fn only_the_leading_argument_is_a_shorthand() {
        for args in [
            a(&["task", "list"]),
            a(&["notify", "--message", "-p"]),
            a(&["notify", "--message", "--print"]),
            a(&["ask", "--help"]),
            a(&["update"]),
            a(&["ask", "serve"]),
            a(&["--desktop"]),
            a(&["--help"]),
            a(&[]),
        ] {
            assert_eq!(map_launch(&args), args, "{args:?}");
        }
    }

    #[test]
    fn desktop_launches_are_refused_only_for_desktop_flags() {
        for args in [
            a(&["--desktop"]),
            a(&["--hidden"]),
            a(&["--hidden", "--desktop"]),
        ] {
            assert_eq!(desktop_refusal(&args), Some(NO_DESKTOP), "{args:?}");
        }
        // A desktop flag that is command data is the command's.
        for args in [
            a(&[]),
            a(&["-p", "--", "--hidden"]),
            a(&["-p", "--hidden"]),
            a(&["ask", "--", "--hidden"]),
            a(&["notify", "--message", "--desktop"]),
            a(&["--", "--desktop"]),
            a(&["--desktop", "extra"]),
        ] {
            assert_eq!(desktop_refusal(&args), None, "{args:?}");
        }
    }

    #[test]
    fn the_refusal_says_which_build_it_is_and_where_the_app_lives() {
        assert!(NO_DESKTOP.contains("engine-only build"));
        assert!(NO_DESKTOP.contains("Phantomyard Desktop"));
        assert!(NO_DESKTOP.contains("desktop bundle"));
    }
}
