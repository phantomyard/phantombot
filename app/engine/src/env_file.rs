//! Port of `src/lib/envFile.ts` — the tiny READ-ONLY `.env` parser for the
//! LEGACY plaintext secrets files.
//!
//! Lives at `$XDG_CONFIG_HOME/phantombot/.env`. As of #452 phantombot never
//! WRITES a `.env` file and never reads one at runtime: the only remaining
//! consumer is `vaultMigrate.ts`, which imports each file once into the
//! encrypted per-persona vaults and stamps it as done. There is deliberately
//! no writer here — a write path into a file nothing reads is a silent
//! data-loss bug.
//!
//! Format: standard shell-style `KEY=value`, one per line, no quoting unless
//! the value contains whitespace or `#` (then the retired writer wrapped it in
//! double quotes). Comments (`#`) and blank lines are skipped.

use crate::js;
use crate::paths;
use std::collections::BTreeMap;

/// `EnvVars`: the parsed `KEY=value` pairs.
pub type EnvVars = BTreeMap<String, String>;

/// `defaultEnvFilePath()`: `PHANTOMBOT_ENV_FILE` if set (empty included —
/// `??` only falls back on null/undefined), else
/// `<xdgConfigHome()>/phantombot/.env`.
pub fn default_env_file_path() -> std::path::PathBuf {
    if let Ok(v) = std::env::var("PHANTOMBOT_ENV_FILE") {
        return std::path::PathBuf::from(v);
    }
    paths::xdg_config_home().join("phantombot").join(".env")
}

/// `defaultEnvFilePath()` with an injected environment lookup.
pub fn default_env_file_path_with(
    env_file: Option<String>,
    config_home: &std::path::Path,
) -> std::path::PathBuf {
    match env_file {
        Some(v) => std::path::PathBuf::from(v),
        None => config_home.join("phantombot").join(".env"),
    }
}

/// `loadEnvFile(path)`: `{}` when the file is missing, else `parseEnv` of its
/// UTF-8 contents. A missing file is not an error; an unreadable one is.
pub fn load_env_file(path: &std::path::Path) -> Result<EnvVars, String> {
    if !path.exists() {
        return Ok(EnvVars::new());
    }
    let text = std::fs::read_to_string(path).map_err(|e| e.to_string())?;
    Ok(parse_env(&text))
}

/// `parseEnv(text)`: trim each line, skip blanks and `#` comments, split on
/// the first `=`, trim key and value; a line with no `=` or a leading `=`
/// (`eq <= 0`) is skipped. Double-quoted values undo the retired writer's
/// escapes in order (`\\` → `\`, then `\"` → `"`); single-quoted values are
/// unwrapped verbatim.
pub fn parse_env(text: &str) -> EnvVars {
    let mut out = EnvVars::new();
    for raw in text.split('\n') {
        let line = js::trim(raw);
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some(eq) = line.find('=') else {
            continue;
        };
        if eq == 0 {
            continue;
        }
        let key = js::trim(&line[..eq]).to_string();
        let mut val = js::trim(&line[eq + 1..]).to_string();
        let chars: Vec<char> = val.chars().collect();
        if chars.len() >= 2 && chars[0] == '"' && chars[chars.len() - 1] == '"' {
            let inner: String = chars[1..chars.len() - 1].iter().collect();
            // Order matters: unescape \\ -> \ first, then \" -> ".
            let inner = inner.replace("\\\\", "\\").replace("\\\"", "\"");
            val = inner;
        } else if chars.len() >= 2 && chars[0] == '\'' && chars[chars.len() - 1] == '\'' {
            val = chars[1..chars.len() - 1].iter().collect();
        }
        out.insert(key, val);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn map(pairs: &[(&str, &str)]) -> EnvVars {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn parses_key_value_lines_skips_comments_and_blanks() {
        let got =
            parse_env("# comment\nFOO=bar\n\n  BAZ=qux  \n# another\nQUOTED=\"with space\"\n");
        assert_eq!(
            got,
            map(&[("FOO", "bar"), ("BAZ", "qux"), ("QUOTED", "with space")])
        );
    }

    #[test]
    fn handles_single_quoted_values() {
        assert_eq!(parse_env("A='hello world'\n"), map(&[("A", "hello world")]));
    }

    #[test]
    fn unescapes_a_double_quoted_value_written_by_an_older_phantombot() {
        let got = parse_env("A=\"say \\\"hi\\\"\"\nB=\"back\\\\slash\"\n");
        assert_eq!(got, map(&[("A", "say \"hi\""), ("B", "back\\slash")]));
    }

    #[test]
    fn skips_lines_without_equals_or_with_leading_equals() {
        assert_eq!(parse_env("NOEQ\n=val\n  A=1\n"), map(&[("A", "1")]));
    }

    #[test]
    fn splits_on_the_first_equals_only() {
        assert_eq!(parse_env("A=b=c\n"), map(&[("A", "b=c")]));
    }

    #[test]
    fn lone_quote_is_not_unwrapped() {
        assert_eq!(parse_env("A=\"\n"), map(&[("A", "\"")]));
        assert_eq!(parse_env("A=''\n"), map(&[("A", "")]));
    }

    #[test]
    fn double_quoted_unescape_order_round_trips_literal_backslash_quote() {
        // The retired writer wrote `\"` as "\\\"": undo \\ then \".
        assert_eq!(parse_env("A=\"\\\\\\\"\"\n"), map(&[("A", "\\\"")]));
    }

    #[test]
    fn load_env_file_returns_empty_map_when_missing() {
        let dir = std::env::temp_dir().join(format!(
            "phantombot-env-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let missing = dir.join("missing.env");
        assert_eq!(load_env_file(&missing).unwrap(), EnvVars::new());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn load_env_file_reads_a_hand_written_legacy_file() {
        let dir = std::env::temp_dir().join(format!(
            "phantombot-env-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(".env");
        std::fs::write(&path, "FOO=bar\nQUOTED=\"a b\"\n").unwrap();
        assert_eq!(
            load_env_file(&path).unwrap(),
            map(&[("FOO", "bar"), ("QUOTED", "a b")])
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn default_env_file_path_prefers_the_override_and_falls_back_to_config_home() {
        let home = PathBuf::from("/tmp/xdg");
        assert_eq!(
            default_env_file_path_with(Some("/custom/.env".to_string()), &home),
            PathBuf::from("/custom/.env")
        );
        assert_eq!(
            default_env_file_path_with(None, &home),
            PathBuf::from("/tmp/xdg/phantombot/.env")
        );
    }
}
