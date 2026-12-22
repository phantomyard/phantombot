//! Should a bare `phantombot` open the full-screen TUI? (`src/lib/tuiGate.ts`,
//! R8).
//!
//! This is a SECOND question asked after the read-only invocation predicate,
//! never a change to it. The gate is TTY-based, not argv-based: only when both
//! stdin and stdout are terminals do we boot the vault and open the app; a
//! bare `phantombot | head` or a CI smoke run prints usage and touches nothing.
//!
//! Launch flags (issue #575) — `--prompt <text>` and `--persona <name>` — seed
//! a TRUSTED turn, so they are refused outright whenever nobody is watching
//! (no TTY, or combined with `--no-tui`), never quietly rerouted to `ask`.
//! `resolve_launch_persona` and `launch_opening_target` resolve the persona
//! ONCE so the vault a launch decrypts and the chat it opens are the same
//! phantom.

/// The flag that opts a bare invocation out of the full-screen renderer.
pub const NO_TUI_FLAG: &str = "--no-tui";
/// Seeds the first chat turn: `phantombot --prompt "…"`.
pub const PROMPT_FLAG: &str = "--prompt";
/// Opens a named persona instead of the default: `phantombot --persona kai`.
pub const PERSONA_FLAG: &str = "--persona";

const HEADLESS_HINT: &str =
    "--prompt and --persona open the interactive TUI and need a terminal on stdin and stdout. \
For headless or scripted use run `phantombot ask`.";

/// `BareInvocationMode`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BareInvocationMode {
    /// Full-screen TUI: chat with the default phantom, or the wizard.
    Tui,
    /// Same pipeline, plain line-mode REPL, no cursor addressing.
    Repl,
    /// Today's behaviour: print usage, touch nothing.
    Usage,
    /// Launch flags that cannot be honoured; see [`parse_launch_flags`].
    Refuse,
}

/// `TtyState`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TtyState {
    pub stdin: bool,
    pub stdout: bool,
}

impl TtyState {
    pub fn new(stdin: bool, stdout: bool) -> Self {
        Self { stdin, stdout }
    }

    /// Read the live TTY state: `IsTerminal` on both streams, never true for a
    /// pipe or a redirected file.
    pub fn current() -> Self {
        use std::io::IsTerminal;
        Self {
            stdin: std::io::stdin().is_terminal(),
            stdout: std::io::stdout().is_terminal(),
        }
    }
}

/// `LaunchFlags`: `prompt` seeds the first chat turn verbatim; `persona` names
/// the phantom to open.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LaunchFlags {
    pub prompt: Option<String>,
    pub persona: Option<String>,
}

/// `validPersonaName` (`src/cli/persona-new.ts`): lowercase letters, digits,
/// `-` or `_`, starting with a letter or digit.
pub fn valid_persona_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    match bytes.next() {
        Some(b) if b.is_ascii_lowercase() || b.is_ascii_digit() => {}
        _ => return false,
    }
    bytes.all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
}

/// Classify a bare invocation. `argv` is the full process argv.
///
/// Anything with a subcommand returns [`BareInvocationMode::Usage`] — "not our
/// business" — so a caller only has to special-case `Tui` and `Repl`.
pub fn bare_invocation_mode(argv: &[String], tty: TtyState) -> BareInvocationMode {
    let args = argv.get(2..).unwrap_or(&[]);
    if args.is_empty() {
        // A REPL still needs a keyboard; without one, a bare pipe gets usage.
        return if tty.stdin && tty.stdout {
            BareInvocationMode::Tui
        } else {
            BareInvocationMode::Usage
        };
    }
    if args.len() == 1 && args[0] == NO_TUI_FLAG {
        return if tty.stdin {
            BareInvocationMode::Repl
        } else {
            BareInvocationMode::Usage
        };
    }
    match parse_launch_flags(argv) {
        None => BareInvocationMode::Usage,
        Some(Err(_)) => BareInvocationMode::Refuse,
        Some(Ok(_)) => {
            if tty.stdin && tty.stdout {
                BareInvocationMode::Tui
            } else {
                BareInvocationMode::Refuse
            }
        }
    }
}

/// Parse a bare invocation's launch flags.
///
/// `None` when argv is not a launch-flag invocation at all (a subcommand,
/// `--help`, an unknown flag) so the caller keeps dispatching it. `Some(Err)`
/// for a launch invocation that must be refused, so the caller can explain why
/// instead of printing usage.
///
/// Both `--flag value` and `--flag=value` are accepted. A flag given twice is
/// an error rather than last-wins, and a detached value never swallows a
/// following flag.
pub fn parse_launch_flags(argv: &[String]) -> Option<Result<LaunchFlags, String>> {
    let args = argv.get(2..).unwrap_or(&[]);
    if args.is_empty() {
        return None;
    }
    let mut out = LaunchFlags::default();
    let mut no_tui = false;
    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        if arg == NO_TUI_FLAG {
            no_tui = true;
            i += 1;
            continue;
        }
        let (name, eq) = match arg.find('=') {
            Some(pos) => (&arg[..pos], Some(pos)),
            None => (arg.as_str(), None),
        };
        if name != PROMPT_FLAG && name != PERSONA_FLAG {
            return None;
        }
        let mut value: Option<String> = None;
        if let Some(pos) = eq {
            value = Some(arg[pos + 1..].to_string());
        } else {
            let next = args.get(i + 1);
            if let Some(v) = next {
                if v.starts_with("--") {
                    // A detached value never swallows a following flag: `--prompt
                    // --no-tui hi` must not seed the literal text "--no-tui".
                    return Some(Err(format!(
                        "{name} needs a value; '{v}' looks like a flag."
                    )));
                }
                value = Some(v.clone());
            }
            i += 1;
        }
        let is_persona = name == PERSONA_FLAG;
        let existing = if is_persona {
            &out.persona
        } else {
            &out.prompt
        };
        if existing.is_some() {
            return Some(Err(format!("{name} was given more than once.")));
        }
        let value = match value {
            Some(v) if !crate::js::trim(&v).is_empty() => v,
            _ => return Some(Err(format!("{name} needs a non-empty value."))),
        };
        // The persona name becomes a directory under personas/ (and picks whose
        // vault is decrypted), so it is held to the same rule `persona new` uses.
        if is_persona && !valid_persona_name(crate::js::trim(&value)) {
            return Some(Err(format!(
                "{name} '{value}' is not a valid persona name."
            )));
        }
        if is_persona {
            out.persona = Some(crate::js::trim(&value).to_string());
        } else {
            out.prompt = Some(value);
        }
        i += 1;
    }
    if out.prompt.is_none() && out.persona.is_none() {
        return None;
    }
    if no_tui {
        return Some(Err(HEADLESS_HINT.to_string()));
    }
    Some(Ok(out))
}

/// Why a launch invocation was refused, for the one line printed before exit 2.
/// Only meaningful when [`bare_invocation_mode`] returned `Refuse`.
pub fn launch_refusal(argv: &[String]) -> String {
    match parse_launch_flags(argv) {
        Some(Err(reason)) => reason,
        _ => HEADLESS_HINT.to_string(),
    }
}

/// Convenience wrapper: true when the full-screen app should open.
pub fn should_open_tui(argv: &[String], tty: TtyState) -> bool {
    bare_invocation_mode(argv, tty) == BareInvocationMode::Tui
}

/// Where a launch's persona name came from — the three rungs of the chain.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LaunchPersonaSource {
    Flag,
    Env,
    Default,
}

/// `LaunchPersona`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchPersona {
    pub name: String,
    pub source: LaunchPersonaSource,
}

/// WHICH PHANTOM A LAUNCH IS FOR — resolved ONCE, here, and then used for
/// everything downstream: the vault the entrypoint decrypts, the
/// unknown-persona check, and the screen the TUI opens.
///
/// Precedence: `--persona` beats the harness-injected `PHANTOMBOT_PERSONA`,
/// which beats the configured default. Resolving it once is the whole point:
/// resolving the vault from the full chain but the chat screen from the flag
/// alone would pair one phantom's decrypted secrets with another's
/// conversation.
pub fn resolve_launch_persona(
    launch: &LaunchFlags,
    env_persona: Option<&str>,
    default_persona: &str,
) -> LaunchPersona {
    if let Some(persona) = &launch.persona {
        return LaunchPersona {
            name: persona.clone(),
            source: LaunchPersonaSource::Flag,
        };
    }
    let from_env = env_persona.map(crate::js::trim).filter(|s| !s.is_empty());
    if let Some(name) = from_env {
        return LaunchPersona {
            name: name.to_string(),
            source: LaunchPersonaSource::Env,
        };
    }
    LaunchPersona {
        name: default_persona.to_string(),
        source: LaunchPersonaSource::Default,
    }
}

/// The message for a launch persona that does not exist on this host, or
/// `None` when it does.
///
/// The three rungs fail differently on purpose: `--persona kia` and
/// `PHANTOMBOT_PERSONA=kia` are refused (the entrypoint already resolved the
/// vault from that name), while a configured default naming a missing persona
/// is the broken-default heal path, not a bad input.
pub fn unknown_launch_persona(
    persona: &LaunchPersona,
    personas: &[impl AsRef<str>],
) -> Option<String> {
    if persona.source == LaunchPersonaSource::Default {
        return None;
    }
    if personas.iter().any(|p| p.as_ref() == persona.name.as_str()) {
        return None;
    }
    let known = if personas.is_empty() {
        "none yet".to_string()
    } else {
        personas
            .iter()
            .map(|p| p.as_ref())
            .collect::<Vec<_>>()
            .join(", ")
    };
    match persona.source {
        LaunchPersonaSource::Flag => Some(format!(
            "no persona named '{}' (personas: {known}).",
            persona.name
        )),
        LaunchPersonaSource::Env => Some(format!(
            "PHANTOMBOT_PERSONA names '{}', which does not exist (personas: {known}).",
            persona.name
        )),
        LaunchPersonaSource::Default => None,
    }
}

/// What a launch opens: a refusal, or the persona to hand the opening screen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LaunchTarget {
    Refusal(String),
    Open {
        /// `None` when the name came from the configured default, so the
        /// default-persona chain (legacy adoption, heal-if-broken) stays as it
        /// is for a bare launch — a resolved default is not a request.
        requested: Option<String>,
        persona: LaunchPersona,
    },
}

/// Check the launch persona exists and say what it opens.
///
/// Takes the ALREADY-RESOLVED persona rather than resolving it: the caller
/// that opened the vault is the only one that can resolve it against the
/// environment this launch actually started in.
pub fn launch_opening_target(persona: LaunchPersona, personas: &[String]) -> LaunchTarget {
    if let Some(refusal) = unknown_launch_persona(&persona, personas) {
        return LaunchTarget::Refusal(refusal);
    }
    let requested = if persona.source == LaunchPersonaSource::Default {
        None
    } else {
        Some(persona.name.clone())
    };
    LaunchTarget::Open { requested, persona }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn argv(args: &[&str]) -> Vec<String> {
        let mut out = vec!["/usr/bin/bun".to_string(), "phantombot".to_string()];
        out.extend(args.iter().map(|s| s.to_string()));
        out
    }

    fn tty(stdin: bool, stdout: bool) -> TtyState {
        TtyState::new(stdin, stdout)
    }

    #[test]
    fn bare_on_a_tty_opens_the_tui() {
        assert_eq!(
            bare_invocation_mode(&argv(&[]), tty(true, true)),
            BareInvocationMode::Tui
        );
        assert!(should_open_tui(&argv(&[]), tty(true, true)));
    }

    #[test]
    fn bare_with_stdout_redirected_prints_usage() {
        assert_eq!(
            bare_invocation_mode(&argv(&[]), tty(true, false)),
            BareInvocationMode::Usage
        );
    }

    #[test]
    fn bare_with_stdin_piped_prints_usage() {
        // `echo hi | phantombot` must not open a full-screen app.
        assert_eq!(
            bare_invocation_mode(&argv(&[]), tty(false, true)),
            BareInvocationMode::Usage
        );
    }

    #[test]
    fn bare_with_neither_tty_prints_usage() {
        assert_eq!(
            bare_invocation_mode(&argv(&[]), tty(false, false)),
            BareInvocationMode::Usage
        );
        assert!(!should_open_tui(&argv(&[]), tty(false, false)));
    }

    #[test]
    fn no_tui_gives_the_line_mode_repl_when_there_is_a_keyboard() {
        assert_eq!(
            bare_invocation_mode(&argv(&[NO_TUI_FLAG]), tty(true, true)),
            BareInvocationMode::Repl
        );
        assert_eq!(
            bare_invocation_mode(&argv(&[NO_TUI_FLAG]), tty(true, false)),
            BareInvocationMode::Repl
        );
    }

    #[test]
    fn no_tui_with_no_keyboard_falls_back_to_usage() {
        assert_eq!(
            bare_invocation_mode(&argv(&[NO_TUI_FLAG]), tty(false, true)),
            BareInvocationMode::Usage
        );
    }

    #[test]
    fn every_other_invocation_is_the_cli_business_tty_or_not() {
        for args in [
            vec!["--help"],
            vec!["--version"],
            vec!["help"],
            vec!["_complete", "--", "do"],
            vec!["doctor"],
            vec!["persona", "new", "x"],
            // --no-tui is only meaningful bare; it must not change a subcommand.
            vec!["doctor", NO_TUI_FLAG],
        ] {
            assert_eq!(
                bare_invocation_mode(&argv(&args), tty(true, true)),
                BareInvocationMode::Usage,
                "expected usage for {args:?}"
            );
        }
    }

    #[test]
    fn prompt_and_persona_open_the_tui_when_a_human_is_watching() {
        assert_eq!(
            parse_launch_flags(&argv(&["--prompt", "ship it"])),
            Some(Ok(LaunchFlags {
                prompt: Some("ship it".into()),
                persona: None
            }))
        );
        assert_eq!(
            parse_launch_flags(&argv(&["--prompt=ship it"])),
            Some(Ok(LaunchFlags {
                prompt: Some("ship it".into()),
                persona: None
            }))
        );
        assert_eq!(
            parse_launch_flags(&argv(&["--persona", "kai", "--prompt", "hi"])),
            Some(Ok(LaunchFlags {
                prompt: Some("hi".into()),
                persona: Some("kai".into())
            }))
        );
        assert_eq!(
            bare_invocation_mode(&argv(&["--prompt", "hi"]), tty(true, true)),
            BareInvocationMode::Tui
        );
        assert_eq!(
            bare_invocation_mode(&argv(&["--persona", "kai"]), tty(true, true)),
            BareInvocationMode::Tui
        );
    }

    #[test]
    fn a_prompt_with_no_terminal_is_refused_never_quietly_rerouted() {
        for t in [tty(false, true), tty(true, false), tty(false, false)] {
            assert_eq!(
                bare_invocation_mode(&argv(&["--prompt", "hi"]), t),
                BareInvocationMode::Refuse
            );
        }
        assert!(launch_refusal(&argv(&["--prompt", "hi"])).contains("phantombot ask"));
    }

    #[test]
    fn no_tui_cannot_be_combined_with_a_prompt() {
        assert_eq!(
            bare_invocation_mode(&argv(&[NO_TUI_FLAG, "--prompt", "hi"]), tty(true, true)),
            BareInvocationMode::Refuse
        );
        assert!(launch_refusal(&argv(&[NO_TUI_FLAG, "--prompt", "hi"])).contains("phantombot ask"));
    }

    #[test]
    fn a_missing_or_empty_value_is_an_error_not_an_empty_prompt() {
        for args in [vec!["--prompt"], vec!["--prompt", "   "], vec!["--prompt="]] {
            let parsed = parse_launch_flags(&argv(&args));
            assert!(
                matches!(parsed, Some(Err(_))),
                "expected error for {args:?}, got {parsed:?}"
            );
            assert_eq!(
                bare_invocation_mode(&argv(&args), tty(true, true)),
                BareInvocationMode::Refuse,
                "expected refusal for {args:?}"
            );
        }
    }

    #[test]
    fn a_detached_value_never_swallows_the_next_flag() {
        let swallowed = parse_launch_flags(&argv(&["--prompt", NO_TUI_FLAG, "hi"]));
        assert!(matches!(swallowed, Some(Err(_))));
        assert_eq!(
            bare_invocation_mode(&argv(&["--prompt", NO_TUI_FLAG, "hi"]), tty(true, true)),
            BareInvocationMode::Refuse
        );
        for args in [
            vec!["--prompt", "--persona", "kai"],
            vec!["--persona", "--prompt", "hi"],
        ] {
            let parsed = parse_launch_flags(&argv(&args));
            assert!(
                matches!(parsed, Some(Err(_))),
                "expected error for {args:?}"
            );
            assert_eq!(
                bare_invocation_mode(&argv(&args), tty(true, true)),
                BareInvocationMode::Refuse
            );
            assert!(launch_refusal(&argv(&args)).contains("looks like a flag"));
        }
    }

    #[test]
    fn an_attached_value_may_legitimately_start_with_dashes() {
        assert_eq!(
            parse_launch_flags(&argv(&["--prompt=--no-tui is the flag"])),
            Some(Ok(LaunchFlags {
                prompt: Some("--no-tui is the flag".into()),
                persona: None
            }))
        );
    }

    #[test]
    fn a_repeated_flag_is_an_error_not_last_wins() {
        let parsed = parse_launch_flags(&argv(&["--prompt", "a", "--prompt", "b"]));
        assert!(matches!(parsed, Some(Err(_))));
    }

    #[test]
    fn persona_is_held_to_the_persona_directory_naming_rule() {
        let parsed = parse_launch_flags(&argv(&["--persona", "../../etc"]));
        assert!(matches!(parsed, Some(Err(_))));
        assert_eq!(
            bare_invocation_mode(&argv(&["--persona", "../../etc"]), tty(true, true)),
            BareInvocationMode::Refuse
        );
    }

    #[test]
    fn launch_flags_never_change_a_subcommand_or_an_unknown_flag() {
        for args in [
            vec!["ask", "--prompt", "hi"],
            vec!["doctor", "--persona", "kai"],
            vec!["--promptx", "hi"],
            vec!["--help"],
        ] {
            assert_eq!(
                parse_launch_flags(&argv(&args)),
                None,
                "expected null for {args:?}"
            );
            assert_eq!(
                bare_invocation_mode(&argv(&args), tty(true, true)),
                BareInvocationMode::Usage,
                "expected usage for {args:?}"
            );
        }
    }

    #[test]
    fn valid_persona_name_matches_the_ts_rule() {
        for ok in ["kai", "lena", "a1", "x_y-z", "0"] {
            assert!(valid_persona_name(ok), "{ok} should be valid");
        }
        for bad in ["", "Kai", "-kai", "_kai", "a b", "a/b", "ä", "kai."] {
            assert!(!valid_persona_name(bad), "{bad} should be invalid");
        }
    }

    #[test]
    fn resolve_launch_persona_precedence() {
        let personas = ["lena", "kai"];
        assert!(personas.contains(&"lena"));
        let flag = LaunchFlags {
            prompt: None,
            persona: Some("kai".into()),
        };
        assert_eq!(
            resolve_launch_persona(&flag, Some("lena"), "robbie"),
            LaunchPersona {
                name: "kai".into(),
                source: LaunchPersonaSource::Flag
            }
        );
        assert_eq!(
            resolve_launch_persona(&LaunchFlags::default(), Some("lena"), "robbie"),
            LaunchPersona {
                name: "lena".into(),
                source: LaunchPersonaSource::Env
            }
        );
        assert_eq!(
            resolve_launch_persona(&LaunchFlags::default(), None, "robbie"),
            LaunchPersona {
                name: "robbie".into(),
                source: LaunchPersonaSource::Default
            }
        );
        // An env var set to whitespace is not a choice.
        assert_eq!(
            resolve_launch_persona(&LaunchFlags::default(), Some("  "), "robbie"),
            LaunchPersona {
                name: "robbie".into(),
                source: LaunchPersonaSource::Default
            }
        );
    }

    #[test]
    fn unknown_launch_persona_messages() {
        let personas = vec!["lena".to_string(), "kai".to_string()];
        let known = LaunchPersona {
            name: "kai".into(),
            source: LaunchPersonaSource::Flag,
        };
        assert_eq!(unknown_launch_persona(&known, &personas), None);
        let bad = LaunchPersona {
            name: "kia".into(),
            source: LaunchPersonaSource::Flag,
        };
        let err = unknown_launch_persona(&bad, &personas).unwrap();
        assert!(err.contains("kia"));
        assert!(err.contains("lena, kai"));
        let empty: Vec<String> = vec![];
        assert!(unknown_launch_persona(&bad, &empty)
            .unwrap()
            .contains("none yet"));
    }

    #[test]
    fn an_unknown_env_persona_is_refused_and_says_which_env_var() {
        let personas = vec!["lena".to_string(), "kai".to_string()];
        let bad = LaunchPersona {
            name: "kia".into(),
            source: LaunchPersonaSource::Env,
        };
        let err = unknown_launch_persona(&bad, &personas).unwrap();
        assert!(err.contains("PHANTOMBOT_PERSONA"));
        assert!(err.contains("kia"));
    }

    #[test]
    fn a_configured_default_that_does_not_exist_is_the_heal_path_not_a_refusal() {
        let personas = vec!["lena".to_string(), "kai".to_string()];
        let ghost = LaunchPersona {
            name: "ghost".into(),
            source: LaunchPersonaSource::Default,
        };
        assert_eq!(unknown_launch_persona(&ghost, &personas), None);
    }

    #[test]
    fn launch_opening_target_pairs_the_vault_and_chat_with_the_same_phantom() {
        let host = vec!["lena".to_string(), "kai".to_string(), "robbie".to_string()];
        let resolved =
            |launch: &LaunchFlags, env: Option<&str>| resolve_launch_persona(launch, env, "robbie");

        // env persona and configured default differ: the ENV persona opens.
        let target = launch_opening_target(
            resolved(
                &LaunchFlags {
                    prompt: Some("hi".into()),
                    persona: None,
                },
                Some("lena"),
            ),
            &host,
        );
        assert_eq!(
            target,
            LaunchTarget::Open {
                requested: Some("lena".into()),
                persona: LaunchPersona {
                    name: "lena".into(),
                    source: LaunchPersonaSource::Env
                },
            }
        );
        // ...and it is the same name the entrypoint resolved for the vault.
        assert_eq!(
            resolve_launch_persona(
                &LaunchFlags {
                    prompt: Some("hi".into()),
                    persona: None
                },
                Some("lena"),
                "robbie"
            )
            .name,
            "lena"
        );

        // the flag still beats the env var.
        let target = launch_opening_target(
            resolved(
                &LaunchFlags {
                    prompt: None,
                    persona: Some("kai".into()),
                },
                Some("lena"),
            ),
            &host,
        );
        assert_eq!(
            target,
            LaunchTarget::Open {
                requested: Some("kai".into()),
                persona: LaunchPersona {
                    name: "kai".into(),
                    source: LaunchPersonaSource::Flag
                },
            }
        );

        // a plain launch requests nothing, so the default chain still runs.
        let target = launch_opening_target(resolved(&LaunchFlags::default(), None), &host);
        assert_eq!(
            target,
            LaunchTarget::Open {
                requested: None,
                persona: LaunchPersona {
                    name: "robbie".into(),
                    source: LaunchPersonaSource::Default
                },
            }
        );

        // an unknown name is a refusal, whichever rung it came from.
        let target = launch_opening_target(
            resolved(
                &LaunchFlags {
                    prompt: None,
                    persona: Some("kia".into()),
                },
                None,
            ),
            &host,
        );
        match target {
            LaunchTarget::Refusal(msg) => assert!(msg.contains("no persona named 'kia'")),
            other => panic!("expected refusal, got {other:?}"),
        }
        let target = launch_opening_target(
            resolved(
                &LaunchFlags {
                    prompt: None,
                    persona: None,
                },
                Some("kia"),
            ),
            &host,
        );
        match target {
            LaunchTarget::Refusal(msg) => assert!(msg.contains("PHANTOMBOT_PERSONA")),
            other => panic!("expected refusal, got {other:?}"),
        }
    }

    /// ECMAScript `String.prototype.trim` parity: JS strips U+FEFF and keeps
    /// U+0085, so a BOM-only prompt is empty for TS and a NEL keeps a name
    /// non-empty there.
    #[test]
    fn trim_matches_ecmascript_whitespace() {
        let args = vec![
            "/usr/bin/bun".to_string(),
            "phantombot".to_string(),
            "--prompt=\u{FEFF}".to_string(),
        ];
        match parse_launch_flags(&args) {
            Some(Err(msg)) => assert!(msg.contains("non-empty value")),
            other => panic!("expected refusal, got {other:?}"),
        }

        let args = vec![
            "/usr/bin/bun".to_string(),
            "phantombot".to_string(),
            "--prompt=\u{85}".to_string(),
        ];
        match parse_launch_flags(&args) {
            Some(Ok(flags)) => assert_eq!(flags.prompt.as_deref(), Some("\u{85}")),
            other => panic!("expected acceptance, got {other:?}"),
        }

        let args = vec![
            "/usr/bin/bun".to_string(),
            "phantombot".to_string(),
            "--persona=kai\u{85}".to_string(),
        ];
        match parse_launch_flags(&args) {
            Some(Err(msg)) => assert!(msg.contains("not a valid persona name")),
            other => panic!("expected refusal, got {other:?}"),
        }

        let args = vec![
            "/usr/bin/bun".to_string(),
            "phantombot".to_string(),
            "--persona=\u{FEFF}kai\u{FEFF}".to_string(),
        ];
        match parse_launch_flags(&args) {
            Some(Ok(flags)) => assert_eq!(flags.persona.as_deref(), Some("kai")),
            other => panic!("expected acceptance, got {other:?}"),
        }
    }
}
