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
//! a warning banner at the TOP of its release notes. The #785 sandbox broke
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
use std::io::Write;
use std::process::{Command, Stdio};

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

fn jq(pr_json: &str) -> String {
    let workflow = read(".github/workflows/release.yml");
    let script = step_run(&workflow, "Resolve originating PR (audit trail only)");
    let filter = Regex::new(r#"BEHAVIOUR_CHANGE=\$\(echo "\$PR_JSON" \| jq -r '([^']+)'\)"#)
        .unwrap()
        .captures(&script)
        .unwrap_or_else(|| panic!("BEHAVIOUR_CHANGE jq filter not found in:\n{script}"))[1]
        .to_string();
    let mut child = Command::new("jq")
        .args(["-r", &filter])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("spawn jq");
    child
        .stdin
        .as_mut()
        .expect("jq stdin")
        .write_all(pr_json.as_bytes())
        .expect("write jq stdin");
    let out = child.wait_with_output().expect("jq output");
    assert!(
        out.status.success(),
        "jq failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn render_notes(behaviour_change: &str, pr_number: &str) -> String {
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
        .env("PR_NUMBER", pr_number)
        .env("PR_TITLE", "Sandbox scheduled wakes")
        .env("BEHAVIOUR_CHANGE", behaviour_change)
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

#[test]
fn flags_a_pr_carrying_the_behaviour_change_label() {
    assert_eq!(
        jq(r#"[{"number":785,"labels":[{"name":"security"},{"name":"behaviour-change"}]}]"#),
        "true"
    );
}

#[test]
fn does_not_flag_an_unlabelled_pr_or_a_direct_push() {
    assert_eq!(jq(r#"[{"number":1,"labels":[{"name":"bug"}]}]"#), "false");
    assert_eq!(jq("[]"), "false");
}

#[test]
fn puts_the_banner_first_linking_the_pr_when_flagged() {
    let notes = render_notes("true", "785");
    assert!(
        notes.starts_with("## ⚠️ Behaviour change"),
        "notes do not start with the banner:\n{notes}"
    );
    assert!(
        notes.contains("Read https://github.com/phantomyard/phantombot/pull/785 before you update")
    );
    assert!(notes.contains("Automated release from workflow run #999"));
}

#[test]
fn links_the_commit_when_there_is_no_pr() {
    assert!(render_notes("true", "").contains(
        "Read https://github.com/phantomyard/phantombot/commit/abc123 before you update"
    ));
}

#[test]
fn leaves_notes_unchanged_when_not_flagged() {
    let notes = render_notes("false", "785");
    assert!(!notes.contains("Behaviour change"));
    assert!(notes.starts_with("Automated release from workflow run #999"));
}
