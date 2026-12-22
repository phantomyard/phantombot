//! Shell tab-completion scripts (src/lib/completion.ts, R7).
//!
//! Completion is dynamic: the per-shell stub scripts emitted here are tiny and,
//! on every `<TAB>`, call back into the hidden `phantombot _complete --
//! <words…>` command, which walks the live command tree and prints one
//! candidate per line. `install` writes these stubs to the user's shell (see
//! [`crate::completion_install`]).
//!
//! Only the script side is ported here. The `_complete` backend walks the whole
//! command surface (subcommands, flags, aliases of every R7 command tree), so
//! it stays on the TypeScript engine until every CLI tree is in Rust; the stubs
//! call `phantombot _complete`, which routes there unchanged.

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
