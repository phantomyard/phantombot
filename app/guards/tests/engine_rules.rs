//! Rules about the engine's source that no unit test can see, because each is
//! about the place nobody wrote a test for: a new way to start a turn, a new
//! reader of a file that must stay unread, a new footer. The scans stop at a
//! file's test module.

use phantomyard_guards::repo_root;
use regex::Regex;
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::LazyLock;

/// Repo-relative path under `app/` -> its production source: comment lines
/// and everything from the first top-level `#[cfg(test)] mod` on left out.
fn sources() -> &'static BTreeMap<String, String> {
    static SOURCES: LazyLock<BTreeMap<String, String>> = LazyLock::new(read_sources);
    &SOURCES
}

fn read_sources() -> BTreeMap<String, String> {
    fn walk(dir: &Path, root: &Path, out: &mut BTreeMap<String, String>) {
        for entry in std::fs::read_dir(dir).unwrap().flatten() {
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().to_string();
            if path.is_dir() {
                if name != "tests" {
                    walk(&path, root, out);
                }
            } else if name.ends_with(".rs") && name != "tests.rs" && !name.ends_with("_tests.rs") {
                let text = std::fs::read_to_string(&path)
                    .unwrap()
                    .replace("\r\n", "\n");
                let rel = path.strip_prefix(root).unwrap().to_string_lossy();
                out.insert(rel.replace('\\', "/"), production(&text));
            }
        }
    }
    let app = repo_root().join("app");
    let mut out = BTreeMap::new();
    walk(&app.join("engine/src"), &app, &mut out);
    walk(&app.join("src-tauri/src"), &app, &mut out);
    for part in ["chat-protocol", "chat-core", "chat-native"] {
        walk(&app.join(part).join("src"), &app, &mut out);
    }
    assert!(out.len() > 200, "the scan found only {} files", out.len());
    out
}

fn production(text: &str) -> String {
    static TEST_MODULE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?m)^#\[cfg\((all\()?test\b[^\n]*\n(#\[[^\n]*\n)*mod \w+ \{").unwrap()
    });
    let end = TEST_MODULE.find(text).map_or(text.len(), |m| m.start());
    text[..end]
        .lines()
        .filter(|l| !l.trim_start().starts_with("//"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// One place that builds a turn.
struct TurnSite {
    file: String,
    /// The variable's name, and the source from its creation to the next one.
    var: String,
    code: String,
}

impl TurnSite {
    /// The value assigned to `field`, if the site assigns it.
    fn assigned(&self, field: &str) -> Option<String> {
        let set = Regex::new(&format!(r"\b{}\.{field}\s*=\s*([^;]+);", self.var)).unwrap();
        set.captures(&self.code).map(|c| c[1].trim().to_string())
    }
}

fn turn_sites_in(file: &str, text: &str) -> Vec<TurnSite> {
    let new = Regex::new(r"let mut (\w+)\s*=\s*TurnInput::new\(").unwrap();
    let starts: Vec<_> = new.captures_iter(text).collect();
    // Any other way to build one would be invisible here, so there is none.
    let all = Regex::new(r"\bTurnInput(::new\(| \{)").unwrap();
    assert_eq!(
        all.find_iter(text).count(),
        starts.len(),
        "{file} builds a TurnInput in a way this guard cannot follow"
    );
    starts
        .iter()
        .enumerate()
        .map(|(i, c)| {
            let from = c.get(0).unwrap().start();
            let to = starts
                .get(i + 1)
                .map_or(text.len(), |n| n.get(0).unwrap().start());
            TurnSite {
                file: file.to_string(),
                var: c[1].to_string(),
                code: text[from..to].to_string(),
            }
        })
        .collect()
}

fn turn_sites() -> Vec<TurnSite> {
    sources()
        .iter()
        // Defines TurnInput.
        .filter(|(file, _)| *file != "engine/src/turn/orchestrator.rs")
        .flat_map(|(file, text)| turn_sites_in(file, text))
        .collect()
}

/// Turns that run with no screen because they are trusted by construction.
/// A closed list: adding to it is a security decision, made in review.
const TRUSTED_WITHOUT_SCREEN: &[&str] = &[
    // The nightly memory cycle: the runtime writes its prompts.
    "engine/src/turn/nightly_driver.rs",
    // A person at a terminal in the account that owns the persona.
    "engine/src/tui/turn_worker.rs",
    // Editor connectors (ACP): a local program that person started.
    "engine/src/acp_turn_bridge.rs",
    // Emoji reactions: both callers drop the ones not from a principal.
    "engine/src/channels/reactions.rs",
];

/// The threat judge runs only when the caller gives the turn a `screen`, and
/// `TurnInput::new` starts with none. Forgetting it is a silent hole: the turn
/// is stamped untrusted, looks screened and reaches the model unjudged.
/// Scheduled tasks once ran that way for as long as the judge had existed.
#[test]
fn every_turn_is_screened_or_on_the_trusted_list() {
    let sites = turn_sites();
    let files: Vec<&str> = sites.iter().map(|s| s.file.as_str()).collect();
    for expected in [
        "engine/src/ask.rs",
        "engine/src/tasks/wake.rs",
        "engine/src/channels/daemon_turn.rs",
        "engine/src/engine/turn.rs",
    ]
    .iter()
    .chain(TRUSTED_WITHOUT_SCREEN)
    {
        assert!(files.contains(expected), "no turn found in {expected}");
    }
    for site in &sites {
        if TRUSTED_WITHOUT_SCREEN.contains(&site.file.as_str()) {
            assert!(
                site.assigned("trusted").is_some(),
                "{} is on the trusted list but does not say so",
                site.file
            );
        } else {
            let screen = site.assigned("screen");
            assert!(
                screen.as_deref().is_some_and(|s| s != "None"),
                "{} starts a turn without a screen",
                site.file
            );
        }
    }
}

/// `phantombot ask` has no principal, so no value of `trusted` is right there.
#[test]
fn ask_never_claims_trust() {
    for site in turn_sites() {
        if site.file == "engine/src/ask.rs" {
            assert_eq!(site.assigned("trusted"), None);
        }
    }
}

#[test]
fn the_turn_scan_sees_what_it_must() {
    let scan = |code: &str| turn_sites_in("x.rs", &production(code));
    let own = scan(
        "let mut a = TurnInput::new(x);\n// a.screen = Some(s);\n\
         let mut b = TurnInput::new(x);\nb.screen = Some(s);\n",
    );
    assert_eq!(own.len(), 2);
    assert_eq!(own[0].assigned("screen"), None, "a comment, or b's screen");
    assert_eq!(own[1].assigned("screen").as_deref(), Some("Some(s)"));
    let test_only =
        scan("fn f() {}\n#[cfg(test)]\nmod tests {\n let mut a = TurnInput::new(x);\n}");
    assert!(test_only.is_empty());
}

/// `harness_thinking_timeout_s` must hold however a turn starts (PR #572);
/// a path that forgets it runs on the runner's own default.
#[test]
fn every_turn_passes_on_the_thinking_timeout() {
    for site in turn_sites() {
        // The nightly cycle has its own limits per stage.
        if site.file != "engine/src/turn/nightly_driver.rs" {
            assert!(
                site.assigned("thinking_timeout_ms").is_some(),
                "{} does not pass on the thinking timeout",
                site.file
            );
        }
    }
}

/// Secrets live in the vault. The old plaintext `.env` is read once, to import
/// it, and never written (#452).
#[test]
fn only_the_vault_import_reads_the_old_env_file() {
    let sources = sources();
    let uses = Regex::new(r"\benv_file\b(::|;)").unwrap();
    let readers: Vec<&str> = sources
        .iter()
        .filter(|(file, text)| {
            !matches!(
                file.as_str(),
                "engine/src/env_file.rs" | "engine/src/lib.rs"
            ) && uses.is_match(text)
        })
        .map(|(file, _)| file.as_str())
        .collect();
    assert_eq!(readers, ["engine/src/vault/bootstrap.rs"]);
    let parser = &sources["engine/src/env_file.rs"];
    for write in ["fs::write", "File::create", "OpenOptions", "fs::rename"] {
        assert!(!parser.contains(write), "env_file.rs writes: {write}");
    }
    let units = &sources["engine/src/services/systemd.rs"];
    let sourced = Regex::new(r#"(?m)(^|"|\\n)EnvironmentFile="#).unwrap();
    assert!(
        !sourced.is_match(units),
        "a systemd unit sources a .env file"
    );
}

/// One design language in every footer: labels start with a capital, esc is
/// always Back and Back is always esc (#471).
#[test]
fn every_footer_speaks_the_same_language() {
    let entry = Regex::new(r#"key: "([^"]+)",\s*label: "([^"]+)""#).unwrap();
    let mut found = 0;
    for (file, text) in sources() {
        if !file.starts_with("engine/src/tui/") {
            continue;
        }
        for c in entry.captures_iter(text) {
            found += 1;
            let (key, label) = (&c[1], &c[2]);
            assert!(
                !label.starts_with(|ch: char| ch.is_lowercase()),
                "{file}: {label} starts without a capital"
            );
            assert_eq!(
                key == "esc",
                label.starts_with("Back"),
                "{file}: {key} {label}"
            );
        }
    }
    assert!(found > 25, "the scan found only {found} footer entries");
}

/// The shared protocol crate and the chat core run in a browser as well: no
/// files, sockets, threads, clock or output of their own (#1283).
#[test]
fn the_shared_protocol_crate_and_the_chat_core_touch_nothing_outside() {
    let outside = Regex::new(
        r"\bstd::(fs|net|thread|env|process|time|io)\b|\b(SystemTime|Instant)\b|::now\(|\btokio\b|\be?print(ln)?!",
    )
    .unwrap();
    // The core gets its random numbers handed in too, so that a test can repeat
    // what it does.
    let chance = Regex::new(r"\bOsRng\b|\b(thread_)?rng\(|::generate\(|\brandom\(").unwrap();
    let (mut protocol, mut core) = (0, 0);
    for (file, text) in sources() {
        let found = if file.starts_with("chat-protocol/") {
            protocol += 1;
            outside.find(text)
        } else if file.starts_with("chat-core/") {
            core += 1;
            outside.find(text).or_else(|| chance.find(text))
        } else {
            continue;
        };
        assert_eq!(found.map(|m| m.as_str()), None, "{file}");
    }
    assert!(
        protocol >= 10 && core >= 5,
        "the scan found only {protocol} and {core} files"
    );
}

#[test]
fn every_pull_request_tests_the_chat_core_and_compiles_it_for_a_browser() {
    let ci = std::fs::read_to_string(repo_root().join(".github/workflows/ci.yml")).unwrap();
    for command in [
        "cargo test --locked -p phantomyard-chat-core -p phantomyard-chat-native",
        "cargo check --locked -p phantomyard-chat-core --target wasm32-unknown-unknown",
    ] {
        let runs = ci.lines().any(|line| line.trim() == command);
        assert!(runs, "ci.yml no longer runs: {command}");
    }
}

/// What a phantom and the chat app must do the same way exists once.
#[test]
fn the_engine_has_no_second_copy_of_the_chat_protocol() {
    let copy = Regex::new(
        r#"\bnip44\b|"pc-v2"|\bgenerate_shared_key\b|\bEventBuilder::auth\b|\["(REQ|AUTH|CLOSE)""#,
    )
    .unwrap();
    for (file, text) in sources() {
        let found = copy.find(text).map(|m| m.as_str());
        if file.starts_with("chat-protocol/") {
            continue;
        }
        assert_eq!(found, None, "{file} belongs in app/chat-protocol");
    }
    let shared = |file: &str| copy.is_match(&sources()[&format!("chat-protocol/src/{file}")]);
    assert!(
        shared("crypto.rs") && shared("relay.rs"),
        "the scan is blind"
    );
}

/// In a browser a plain `#[test]` is left out without a word, so every test
/// module of the shared crate uses the attribute that runs there too.
#[test]
fn every_test_of_the_shared_protocol_crate_also_runs_in_a_browser() {
    fn walk(dir: &Path, modules: &mut usize) {
        for entry in std::fs::read_dir(dir).unwrap().flatten() {
            let path = entry.path();
            if path.is_dir() {
                walk(&path, modules);
                continue;
            }
            let text = std::fs::read_to_string(&path).unwrap();
            // Every part up to the next test module's start.
            for part in text.split("#[cfg(test)]\nmod ") {
                if part.contains("#[test]") {
                    *modules += 1;
                    let runs = part.contains("use wasm_bindgen_test::wasm_bindgen_test as test;");
                    assert!(runs, "{}", path.display());
                }
            }
        }
    }
    let mut modules = 0;
    walk(&repo_root().join("app/chat-protocol/src"), &mut modules);
    assert!(modules >= 8, "the scan found only {modules} test modules");
}
