//! Guards on `release.yml`, ported from
//! `tests/release-workflow-action-pinning.test.ts` and
//! `tests/release-workflow-behaviour-change.test.ts`.
//!
//! Action pinning: release.yml is the only workflow that handles code-signing
//! credentials — it passes ES_USERNAME / ES_PASSWORD / ES_CREDENTIAL_ID /
//! ES_TOTP_SECRET to the eSigner action. Every step in that job runs on the
//! same runner BEFORE those secrets are exposed, so any action referenced by a
//! mutable ref (a branch or a major tag like @v4, both of which can be deleted
//! and re-pushed at the same name) is part of the credential path: a
//! compromised retag can alter the workspace or toolchain, append to
//! GITHUB_PATH/GITHUB_ENV, or leave a process behind to observe the signing
//! credentials later in the job. The guard fails the moment an unpinned
//! `uses:` is added back.
//!
//! Behaviour-change banner (#797): a PR labelled `behaviour-change` must put
//! a warning banner at the TOP of the release notes. The #785 sandbox broke
//! existing scheduled tasks and the notes said nothing beyond the PR title.
//! These tests run the workflow's real shell and jq, so deleting either half
//! of the wiring turns them red.
//!
//! POSIX-only guard: the behaviour-change cases run the workflow's own `bash` and
//! `jq`, so the target is gated to unix — `cargo test --workspace` on a Windows
//! checkout must still compile (`jq` is not part of a Windows toolchain).
#![cfg(unix)]

use phantomyard_guards::read;
use regex::Regex;
use std::process::Command;

fn sha_ref(s: &str) -> bool {
    s.len() == 40
        && s.bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

struct UseRef {
    line: usize,
    raw: String,
    action: String,
    reference: String,
    comment: String,
}

fn collect_uses(text: &str) -> Vec<UseRef> {
    let re = Regex::new(r"^\s*(?:-\s+)?uses:\s*(\S+)\s*(#.*)?$").unwrap();
    let mut out = Vec::new();
    for (i, raw) in text.lines().enumerate() {
        let Some(caps) = re.captures(raw) else {
            continue;
        };
        let value = caps[1].to_string();
        // Local (./path) and docker:// references are not fetched from a
        // mutable upstream git ref, so they are out of scope for this rule.
        if value.starts_with("./") || value.starts_with("docker://") {
            continue;
        }
        // The Bun build target in release.yml is not a value; only the
        // `uses:` lines reach here (this guard is the uses: collector).
        let at = value.rfind('@');
        let (action, reference) = match at {
            Some(i) => (value[..i].to_string(), value[i + 1..].to_string()),
            None => (value.clone(), String::new()),
        };
        let comment = caps
            .get(2)
            .map(|m| m.as_str().trim().to_string())
            .unwrap_or_default();
        out.push(UseRef {
            line: i + 1,
            raw: raw.trim().to_string(),
            action,
            reference,
            comment,
        });
    }
    out
}

#[test]
fn action_pinning() {
    let text = read(".github/workflows/release.yml");
    let uses = collect_uses(&text);
    assert!(
        !uses.is_empty(),
        "no external action found — the guard is looking at nothing"
    );

    let unpinned: Vec<String> = uses
        .iter()
        .filter(|u| !sha_ref(&u.reference))
        .map(|u| format!("line {}: {}", u.line, u.raw))
        .collect();
    assert!(
        unpinned.is_empty(),
        "unpinned actions in release.yml: {unpinned:#?}"
    );

    let version = Regex::new(r"^#\s*v?\d+\.\d+").unwrap();
    let undocumented: Vec<String> = uses
        .iter()
        .filter(|u| !version.is_match(&u.comment))
        .map(|u| format!("line {}: {}", u.line, u.raw))
        .collect();
    assert!(
        undocumented.is_empty(),
        "actions without a `# vX.Y.Z` comment: {undocumented:#?}"
    );

    let signer: Vec<&UseRef> = uses
        .iter()
        .filter(|u| u.action == "SSLcom/esigner-codesign")
        .collect();
    assert!(!signer.is_empty(), "the reviewed eSigner action is gone");
    for s in signer {
        assert!(sha_ref(&s.reference), "eSigner is unpinned: {}", s.raw);
    }
}

/// The `run:` script of the step with this exact `name:` in a workflow file.
fn step_run(workflow: &str, name: &str) -> String {
    let lines: Vec<&str> = workflow.lines().collect();
    let marker = format!("- name: {name}");
    let start = lines
        .iter()
        .position(|l| l.trim() == marker)
        .unwrap_or_else(|| panic!("step not found: {name}"));
    for (i, line) in lines.iter().enumerate().skip(start + 1) {
        let trimmed = line.trim_start();
        if trimmed.starts_with("- name:") || trimmed.starts_with("- uses:") {
            break;
        }
        let indent = line.len() - trimmed.len();
        if let Some(rest) = trimmed.strip_prefix("run:") {
            let rest = rest.trim();
            if rest == "|" || rest == "|-" || rest == ">" || rest == ">-" {
                let mut body: Vec<&str> = Vec::new();
                for next in lines.iter().skip(i + 1) {
                    let next_trimmed = next.trim_start();
                    let next_indent = next.len() - next_trimmed.len();
                    if !next_trimmed.is_empty() && next_indent <= indent {
                        break;
                    }
                    body.push(next);
                }
                while body.last().is_some_and(|l| l.trim().is_empty()) {
                    body.pop();
                }
                let base = body
                    .iter()
                    .filter(|l| !l.trim().is_empty())
                    .map(|l| l.len() - l.trim_start().len())
                    .min()
                    .unwrap_or(0);
                return body
                    .iter()
                    .map(|l| if l.len() >= base { &l[base..] } else { "" })
                    .collect::<Vec<_>>()
                    .join("\n");
            }
            return rest.to_string();
        }
    }
    panic!("step has no run script: {name}");
}

/// Runs the workflow's own "What is new" script with a `gh` that answers from
/// fixtures through the real `jq`. Returns success, and what it printed or put
/// out.
fn whats_new(releases: &str, commits: &str, pulls: &[(&str, &str)]) -> (bool, String) {
    let workflow = read(".github/workflows/release.yml");
    let script = step_run(&workflow, "What is new since the previous release");
    let dir = tempfile::tempdir().expect("temp dir");
    let file = |name: &str, text: &str| std::fs::write(dir.path().join(name), text).unwrap();
    file("releases.json", releases);
    file("compare.json", commits);
    for (sha, json) in pulls {
        file(&format!("pulls-{sha}.json"), json);
    }
    // gh api [--paginate] <path> --jq <filter>
    file(
        "gh",
        r#"#!/usr/bin/env bash
set -euo pipefail
shift
[ "$1" = --paginate ] && shift
case "$1" in
  */releases*) f=releases.json ;;
  */compare/v1.1.576...tip*) f=compare.json ;;
  */commits/*/pulls) f=${1%/pulls}; f=pulls-${f##*/}.json ;;
  *) echo "unexpected: $1" >&2; exit 1 ;;
esac
exec jq -r "$3" "$FIXTURES/$f"
"#,
    );
    use std::os::unix::fs::PermissionsExt;
    let gh = dir.path().join("gh");
    std::fs::set_permissions(gh, std::fs::Permissions::from_mode(0o755)).unwrap();
    let path = std::env::var("PATH").unwrap_or_default();
    let output = dir.path().join("output");
    let out = Command::new("bash")
        .args(["-e", "-c", &script])
        .env_clear()
        .env("PATH", format!("{}:{path}", dir.path().display()))
        .env("FIXTURES", dir.path())
        .env("REPO", "phantomyard/phantombot")
        .env("SERVER_URL", "https://github.com")
        .env("SHA", "tip")
        .env("GITHUB_OUTPUT", &output)
        .env("GITHUB_STEP_SUMMARY", dir.path().join("summary"))
        .output()
        .expect("run the what-is-new step");
    let text = if out.status.success() {
        std::fs::read_to_string(output).expect("GITHUB_OUTPUT")
    } else {
        format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        )
    };
    (out.status.success(), text)
}

/// Newest commit first, as GitHub sorts them; the highest version is a
/// prerelease, and neither the draft nor the other product's tag counts.
const RELEASES: &str = r#"[
  {"tag_name":"v1.1.99","draft":false},
  {"tag_name":"v1.1.900","draft":true},
  {"tag_name":"app-v1.1.901","draft":false},
  {"tag_name":"v1.1.576","draft":false},
  {"tag_name":"v1.1.574","draft":false}]"#;

fn render_notes(behaviour_changes: &str) -> String {
    let workflow = read(".github/workflows/release.yml");
    let script = step_run(&workflow, "Write release notes to file");
    let dir = tempfile::tempdir().expect("temp dir");
    let path = std::env::var("PATH").unwrap_or_default();
    let out = Command::new("bash")
        .args(["-e", "-c", &script])
        .current_dir(dir.path())
        .env_clear()
        .env("PATH", path)
        .env("TAG", "v1.1.999")
        .env("PREVIOUS", "v1.1.576")
        .env(
            "CHANGES",
            "- Sandbox scheduled wakes (#785)\n- Faster (#786)",
        )
        .env("BEHAVIOUR_CHANGES", behaviour_changes)
        .env("RUN_NUMBER", "999")
        .env("RUN_ID", "1")
        .env("REPO", "phantomyard/phantombot")
        .env("SERVER_URL", "https://github.com")
        .env("SHA", "abc123")
        .output()
        .expect("run release-notes step");
    assert!(
        out.status.success(),
        "release-notes step failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    std::fs::read_to_string(dir.path().join("release-notes.md")).expect("release-notes.md")
}

/// The Actions menu is these files, by these names. Nobody should have to
/// guess what an entry is for: the two buttons are numbered in the order they
/// are used, and the rest says it runs by itself.
#[test]
fn the_actions_menu_explains_itself() {
    let dir = phantomyard_guards::repo_root().join(".github/workflows");
    let mut menu: Vec<(String, String)> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .map(|file| {
            let text = read(&format!(".github/workflows/{file}"));
            let name = text.lines().find_map(|l| l.strip_prefix("name: "));
            let name = name.expect("a workflow without a name").trim_matches('"');
            (file, name.to_string())
        })
        .collect();
    menu.sort();
    let menu: Vec<(&str, &str)> = menu.iter().map(|(f, n)| (&**f, &**n)).collect();
    assert_eq!(
        menu,
        [
            ("ci.yml", "Automatic: PR checks"),
            ("deploy-pages.yml", "Automatic: Docs site"),
            ("promote.yml", "2. Promote to Stable"),
            // The path is the version counter; see the file's header.
            ("release.yml", "1. Publish Preview"),
        ]
    );
}

#[test]
fn both_buttons_run_only_when_pressed() {
    for file in ["release.yml", "promote.yml"] {
        let text = read(&format!(".github/workflows/{file}"));
        let on = text.split_once("\non:\n").expect("on:").1;
        let triggers: Vec<&str> = on
            .lines()
            .take_while(|l| l.is_empty() || l.starts_with(' '))
            .filter(|l| l.starts_with("  ") && !l.starts_with("   "))
            .collect();
        assert_eq!(triggers, ["  workflow_dispatch:"], "{file}");
    }
}

#[test]
fn a_preview_is_published_from_main_only() {
    let script = step_run(
        &read(".github/workflows/release.yml"),
        "Only main is published",
    );
    for (reference, ok) in [("refs/heads/main", true), ("refs/heads/x", false)] {
        let status = Command::new("bash")
            .args(["-e", "-c", &script])
            .env("REF", reference)
            .output()
            .unwrap()
            .status;
        assert_eq!(status.success(), ok, "{reference}");
    }
}

#[test]
fn lists_every_pr_since_the_highest_version_and_flags_behaviour_changes() {
    let (ok, out) = whats_new(
        RELEASES,
        r#"{"commits":[
          {"sha":"a1","commit":{"message":"One (#785)\n\nbody"}},
          {"sha":"a2","commit":{"message":"One, second commit"}},
          {"sha":"b1","commit":{"message":"Two (#786)"}},
          {"sha":"c1","commit":{"message":"Straight to main\n\nbody"}}]}"#,
        &[
            (
                "a1",
                r#"[{"number":785,"title":"One $(x) `y`","labels":[{"name":"security"},{"name":"behaviour-change"}]}]"#,
            ),
            (
                "a2",
                r#"[{"number":785,"title":"One $(x) `y`","labels":[{"name":"behaviour-change"}]}]"#,
            ),
            (
                "b1",
                r#"[{"number":786,"title":"Two","labels":[{"name":"bug"}]},{"number":787,"title":"Three","labels":[{"name":"behaviour-change"}]}]"#,
            ),
            ("c1", "[]"),
        ],
    );
    assert!(ok, "{out}");
    assert_eq!(
        out,
        "previous=v1.1.576\n\
         changes<<END\n\
         - One $(x) `y` (#785)\n\
         - Two (#786)\n\
         - Three (#787)\n\
         - Straight to main (https://github.com/phantomyard/phantombot/commit/c1)\n\
         END\n\
         behaviour_changes<<END\n\
         - One $(x) `y`: https://github.com/phantomyard/phantombot/pull/785\n\
         - Three: https://github.com/phantomyard/phantombot/pull/787\n\
         END\n"
    );
}

#[test]
fn stops_when_there_is_nothing_new_or_a_lookup_fails() {
    let (ok, out) = whats_new(RELEASES, r#"{"commits":[]}"#, &[]);
    assert!(!ok && out.contains("nothing to publish: v1.1.576"), "{out}");

    // No answer for this commit's PR: its label could be the one that matters.
    let commits = r#"{"commits":[{"sha":"a1","commit":{"message":"One"}}]}"#;
    let (ok, out) = whats_new(RELEASES, commits, &[]);
    assert!(!ok, "{out}");

    let (ok, out) = whats_new("[]", commits, &[]);
    assert!(!ok && out.contains("no previous release"), "{out}");
}

#[test]
fn puts_the_banner_first_linking_the_pr_when_flagged() {
    let link = "- Sandbox scheduled wakes: https://github.com/phantomyard/phantombot/pull/785";
    let notes = render_notes(link);
    assert!(
        notes.starts_with("## ⚠️ Behaviour change"),
        "notes do not start with the banner:\n{notes}"
    );
    assert!(notes.find(link).unwrap() < notes.find("## New since v1.1.576").unwrap());
}

#[test]
fn starts_with_what_is_new_when_nothing_is_flagged() {
    let notes = render_notes("");
    assert!(!notes.contains("Behaviour change"));
    assert!(
        notes.starts_with(
            "## New since v1.1.576\n\n- Sandbox scheduled wakes (#785)\n- Faster (#786)\n"
        ),
        "{notes}"
    );
    assert!(notes.contains("phantombot/commit/abc123"));
}
