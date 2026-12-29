//! Shell tab-completion scripts (src/lib/completion.ts, R7).
//!
//! Completion is dynamic: the per-shell stub scripts emitted here are tiny and,
//! on every `<TAB>`, call back into the hidden `phantombot _complete --
//! <words…>` command, which walks the live command tree and prints one
//! candidate per line. `install` writes these stubs to the user's shell (see
//! [`crate::completion_install`]).
//!
//! [`complete_main`] is that backend. It reads the same command tables the
//! parser and `--help` use, so a completion cannot name a flag that does not
//! exist, and it never opens the vault or writes to disk.

use crate::cli::{ArgKind, CommandDef};
use crate::{
    acp, decision_model, device, doctor_cli, env, group, install, judge, maintain, mcp, memory,
    misc, notify, p2p, persona_cli, reply_mode, run_cli, service, setup, tasks, vault, workspace,
};

/// The hidden subcommand the shell stubs call.
pub const COMPLETE_SUBCOMMAND: &str = "_complete";

/// `mainCommand` (src/cli/index.ts): every command, in its order.
const ROOT: CommandDef = CommandDef {
    name: "phantombot",
    description: "",
    args: &[],
    subcommands: &[
        persona_cli::PERSONA,
        maintain::BACKFILL_IDENTITY,
        setup::TELEGRAM,
        setup::PHANTOMCHAT,
        setup::HARNESS,
        misc::EMBEDDING,
        env::ENV,
        vault::VAULT,
        mcp::MCP,
        setup::INIT,
        install::INSTALL,
        install::UNINSTALL,
        run_cli::RUN,
        service::START,
        service::STOP,
        service::RESTART,
        service::LOGS,
        misc::ASK,
        misc::BROWSER,
        acp::ACP,
        memory::MEMORY,
        notify::NOTIFY,
        misc::HEARTBEAT,
        setup::NIGHTLY,
        doctor_cli::DOCTOR,
        tasks::TASK,
        crate::jobs::cli::JOB,
        tasks::tick_entry::TICK,
        maintain::UPDATE,
        maintain::FIX_SIGNING,
        misc::VOICE,
        decision_model::DECISION_MODEL,
        decision_model::JEV,
        reply_mode::REPLY_MODE,
        p2p::P2P,
        device::DEVICE,
        group::GROUP,
        judge::JUDGE,
        workspace::WORKSPACE,
    ],
    run: None,
};

/// `computeCompletions`: candidates for the last of `tokens` (the word under
/// the cursor, possibly empty), given the words typed before it.
fn compute_completions(tokens: &[String]) -> Vec<String> {
    let (current, completed) = match tokens.split_last() {
        Some((last, before)) => (last.as_str(), before),
        None => ("", tokens),
    };
    // Flags never select a subcommand; the first other word that is not a
    // subcommand is a positional of the current command, so descent stops.
    let mut path: Vec<&CommandDef> = vec![&ROOT];
    for word in completed.iter().filter(|w| !w.starts_with('-')) {
        let node = path[path.len() - 1];
        match node.subcommands.iter().find(|c| c.name == word) {
            Some(next) => path.push(next),
            None => break,
        }
    }
    let node = path[path.len() - 1];

    let pool: Vec<String> = if !current.starts_with('-') && !node.subcommands.is_empty() {
        node.subcommands
            .iter()
            .map(|c| c.name.to_string())
            .collect()
    } else {
        flags(node, path.len() == 1)
    };
    let mut out: Vec<String> = Vec::new();
    for candidate in pool {
        if candidate.starts_with(current) && !out.contains(&candidate) {
            out.push(candidate);
        }
    }
    out
}

fn flags(node: &CommandDef, is_root: bool) -> Vec<String> {
    let mut out = Vec::new();
    for arg in node.args {
        if matches!(arg.kind, ArgKind::Positional) {
            continue;
        }
        out.push(format!("--{}", arg.name));
        if matches!(arg.kind, ArgKind::Boolean) {
            out.push(format!("--no-{}", arg.name));
        }
        if let Some(alias) = arg.alias {
            let dashes = if alias.len() == 1 { "-" } else { "--" };
            out.push(format!("{dashes}{alias}"));
        }
    }
    out.push("--help".to_string());
    if is_root {
        out.push("--version".to_string());
    }
    out
}

/// `phantombot _complete -- <words…>`: one candidate per line, always exit 0.
pub fn complete_main(args: &[String]) -> i32 {
    use std::io::Write;
    let tokens = match args.iter().position(|a| a == "--") {
        Some(i) => &args[i + 1..],
        None => args,
    };
    let text: String = compute_completions(tokens)
        .iter()
        .map(|c| format!("{c}\n"))
        .collect();
    let _ = std::io::stdout().write_all(text.as_bytes());
    0
}

/// The shells `completionScript` emits a script for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CompletionShell {
    Bash,
    Zsh,
    Fish,
}

/// `COMPLETION_SHELLS`: bash, zsh, fish, in the order the installer walks them.
pub const COMPLETION_SHELLS: [CompletionShell; 3] = [
    CompletionShell::Bash,
    CompletionShell::Zsh,
    CompletionShell::Fish,
];

impl CompletionShell {
    pub fn as_str(self) -> &'static str {
        match self {
            CompletionShell::Bash => "bash",
            CompletionShell::Zsh => "zsh",
            CompletionShell::Fish => "fish",
        }
    }
}

/// `isCompletionShell`: the union guard on the shell name.
pub fn is_completion_shell(value: &str) -> bool {
    COMPLETION_SHELLS.iter().any(|s| s.as_str() == value)
}

/// `completionScript(shell, program = "phantombot")`: the shell script that
/// wires `<TAB>` to the dynamic `_complete` backend.
pub fn completion_script(shell: CompletionShell, program: &str) -> String {
    match shell {
        CompletionShell::Bash => bash_script(program),
        CompletionShell::Zsh => zsh_script(program),
        CompletionShell::Fish => fish_script(program),
    }
}

fn bash_script(program: &str) -> String {
    format!(
        r#"# {program} bash completion (installed by `{program} install`)
_{program}_complete() {{
  local cword="${{COMP_CWORD}}"
  local cur="${{COMP_WORDS[cword]}}"
  local tokens=("${{COMP_WORDS[@]:1:cword}}")
  local reply
  reply="$({program} _complete -- "${{tokens[@]}}" 2>/dev/null)"
  local IFS=$'\n'
  COMPREPLY=($(compgen -W "${{reply}}" -- "${{cur}}"))
}}
complete -F _{program}_complete {program}
"#
    )
}

fn zsh_script(program: &str) -> String {
    format!(
        r#"#compdef {program}
# {program} zsh completion (installed by `{program} install`)
_{program}() {{
  local -a reply
  local -a tokens
  tokens=("${{(@)words[2,$CURRENT]}}")
  local raw
  raw="$({program} _complete -- "${{tokens[@]}}" 2>/dev/null)"
  [[ -n "$raw" ]] && reply=("${{(@f)raw}}")
  compadd -- "${{reply[@]}}"
}}
compdef _{program} {program}
"#
    )
}

fn fish_script(program: &str) -> String {
    format!(
        r#"# {program} fish completion (installed by `{program} install`)
function __{program}_complete
    set -l tokens (commandline -opc)
    set -e tokens[1]
    set -l current (commandline -ct)
    {program} _complete -- $tokens "$current" 2>/dev/null
end
complete -c {program} -f -a '(__{program}_complete)'
"#
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn complete(words: &[&str]) -> Vec<String> {
        compute_completions(&words.iter().map(|w| w.to_string()).collect::<Vec<_>>())
    }

    #[test]
    fn the_root_offers_every_command_the_help_names() {
        let all = complete(&[""]);
        for group in crate::root_help::HELP_GROUPS {
            for name in group.commands {
                assert!(all.iter().any(|c| c == name), "{name}");
            }
        }
        assert_eq!(complete(&["--"]), ["--help", "--version"]);
        assert_eq!(complete(&[]), all);
    }

    #[test]
    fn subcommands_then_flags_filtered_by_the_typed_prefix() {
        assert_eq!(complete(&["pers"]), ["persona"]);
        assert_eq!(complete(&["vault", "un"]), ["unset"]);
        assert!(complete(&["task", "add", ""]).contains(&"--in".to_string()));
        assert_eq!(complete(&["tick", "--"]), ["--run-task", "--help"]);
        // A word that is no subcommand is a positional: descent stops there.
        assert_eq!(complete(&["vault", "nope", "un"]), ["unset"]);
        assert!(complete(&["zzz"]).is_empty());
    }

    #[test]
    fn every_supported_shell_is_a_valid_non_empty_script() {
        for shell in COMPLETION_SHELLS {
            let script = completion_script(shell, "phantombot");
            assert!(!script.is_empty());
            assert!(script.contains("phantombot _complete"));
        }
    }

    #[test]
    fn bash_wires_a_completion_function() {
        let script = completion_script(CompletionShell::Bash, "phantombot");
        assert!(script.contains("complete -F _phantombot_complete phantombot"));
        assert!(script.contains(r#"local IFS=$'\n'"#));
        assert!(script.contains(r#"local cur="${COMP_WORDS[cword]}""#));
    }

    #[test]
    fn zsh_registers_via_compdef() {
        let script = completion_script(CompletionShell::Zsh, "phantombot");
        assert!(script.contains("compdef _phantombot phantombot"));
        assert!(script.starts_with("#compdef phantombot\n"));
    }

    #[test]
    fn fish_disables_file_completion() {
        let script = completion_script(CompletionShell::Fish, "phantombot");
        assert!(script.contains("complete -c phantombot -f -a '(__phantombot_complete)'"));
    }

    #[test]
    fn a_custom_program_name_renames_the_function_and_the_call() {
        let script = completion_script(CompletionShell::Bash, "phantomyard-ai");
        assert!(script.contains("_phantomyard-ai_complete()"));
        assert!(script.contains("complete -F _phantomyard-ai_complete phantomyard-ai"));
        assert!(script.contains("reply=\"$(phantomyard-ai _complete --"));
    }

    #[test]
    fn is_completion_shell_guards_the_union() {
        assert!(is_completion_shell("bash"));
        assert!(is_completion_shell("zsh"));
        assert!(is_completion_shell("fish"));
        assert!(!is_completion_shell("powershell"));
        assert!(!is_completion_shell(""));
    }
}
