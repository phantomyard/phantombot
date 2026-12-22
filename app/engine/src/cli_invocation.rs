//! How the CLI was invoked, before the citty dispatcher runs
//! (src/lib/cliInvocation.ts: `isReadOnlyInvocation`, `isVersionInvocation`).
//!
//! Both take the full `process.argv` (element 0 = runtime, 1 = script) and
//! read `argv.slice(2)`. They are the entrypoint's purity predicates: a
//! read-only invocation must not touch disk or provision state, and
//! `--version` alone is answered by the entrypoint itself (bare version on
//! stdout, not consola's `[log] ` prefix).

/// `isReadOnlyInvocation`: true for `--help`/`-h`, `--version`/`-v`, the
/// `help` subcommand, the hidden `_complete` completion backend, or a bare
/// call with no subcommand.
pub fn is_read_only_invocation(argv: &[String]) -> bool {
    let args = argv.get(2..).unwrap_or(&[]);
    let Some(first) = args.first() else {
        return true;
    };
    matches!(
        first.as_str(),
        "--help" | "-h" | "--version" | "-v" | "help" | "_complete"
    )
}

/// `isVersionInvocation`: true for exactly `phantombot --version`.
pub fn is_version_invocation(argv: &[String]) -> bool {
    let args = argv.get(2..).unwrap_or(&[]);
    args.len() == 1 && args[0] == "--version"
}

#[cfg(test)]
mod tests {
    use super::*;

    fn argv(rest: &[&str]) -> Vec<String> {
        let mut v = vec!["bun".to_string(), "phantombot".to_string()];
        v.extend(rest.iter().map(|s| s.to_string()));
        v
    }

    #[test]
    fn bare_invocation_is_read_only() {
        assert!(is_read_only_invocation(&argv(&[])));
        assert!(is_read_only_invocation(&[]));
        assert!(is_read_only_invocation(&["bun".to_string()]));
    }

    #[test]
    fn help_and_version_forms_are_read_only() {
        for flag in ["--help", "-h", "--version", "-v", "help", "_complete"] {
            assert!(is_read_only_invocation(&argv(&[flag])), "{flag}");
        }
    }

    #[test]
    fn read_only_only_checks_the_first_arg() {
        // `_complete` takes trailing words; `--help <cmd>` still counts.
        assert!(is_read_only_invocation(&argv(&["_complete", "--", "foo"])));
        assert!(is_read_only_invocation(&argv(&["--help", "workspace"])));
        // The flag in a later position is not the entrypoint's question.
        assert!(!is_read_only_invocation(&argv(&["workspace", "--help"])));
        assert!(!is_read_only_invocation(&argv(&["ask", "--version"])));
    }

    #[test]
    fn non_read_only_invocations() {
        assert!(!is_read_only_invocation(&argv(&["ask"])));
        assert!(!is_read_only_invocation(&argv(&["--no-tui"])));
        assert!(!is_read_only_invocation(&argv(&["--prompt", "hi"])));
        assert!(!is_read_only_invocation(&argv(&[""])));
    }

    #[test]
    fn version_invocation_is_exactly_version_flag() {
        assert!(is_version_invocation(&argv(&["--version"])));
        // `-v` is read-only but not the bare-version answer.
        assert!(!is_version_invocation(&argv(&["-v"])));
        assert!(!is_version_invocation(&argv(&["--version", "x"])));
        assert!(!is_version_invocation(&argv(&["--help"])));
        assert!(!is_version_invocation(&argv(&[])));
        assert!(!is_version_invocation(&[]));
    }
}
