use super::*;
use crate::vault::capture_output;

/// Fri 2026-12-18T10:03:00Z: no zone transition anywhere near it.
const T0: i64 = 1_797_588_180_000;

struct Fixture {
    root: std::path::PathBuf,
    db: std::path::PathBuf,
}

impl Fixture {
    fn new(tag: &str) -> Self {
        let root = std::env::temp_dir().join(format!(
            "phantombot-task-add-{tag}-{}-{}",
            std::process::id(),
            crate::js::now_ms()
        ));
        std::fs::create_dir_all(root.join("omar/memory")).unwrap();
        let db = root.join("memory.sqlite");
        drop(crate::memory::store::open(&db).unwrap());
        Self { root, db }
    }

    fn store(&self) -> Store {
        store::open_write(&self.db).expect("the engine's own schema opens for a write")
    }

    /// The exit code, stdout and stderr of one add in the given env.
    fn add_env(&self, input: &AddInput, env: &[(&str, &str)]) -> (Option<i32>, String, String) {
        let get = |name: &str| {
            env.iter()
                .find(|(k, _)| *k == name)
                .map(|(_, v)| v.to_string())
        };
        let st = self.store();
        capture_output(|| {
            add_to(
                &st,
                &self.db,
                &self.root.join("index.sqlite"),
                &self.root.join("omar"),
                "omar",
                input,
                &get,
                T0,
            )
        })
    }

    fn add(&self, input: &AddInput) -> (Option<i32>, String, String) {
        self.add_env(input, &[])
    }

    fn rows(&self) -> Vec<Task> {
        self.store().all_active().unwrap()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn input() -> AddInput {
    AddInput {
        prompt: "-check mail".into(),
        description: "mail check".into(),
        ..AddInput::default()
    }
}

fn some(s: &str) -> Option<String> {
    Some(s.into())
}

fn refused(f: &Fixture, i: AddInput, message: &str) {
    assert_eq!(
        f.add(&i),
        (Some(2), String::new(), format!("{message}\n")),
        "{i:?}"
    );
}

#[test]
fn every_refusal_prints_its_line_and_writes_nothing() {
    let f = Fixture::new("refuse");
    refused(&f, input(), "one-off task requires --in or --at.");
    refused(
        &f,
        AddInput {
            command: some("  "),
            ..input()
        },
        "--command cannot be empty.",
    );
    refused(
        &f,
        AddInput {
            every: some("1h"),
            rel_in: some("5m"),
            ..input()
        },
        "--every cannot be combined with --in or --at.",
    );
    refused(
        &f,
        AddInput {
            abs_at: some("2020-01-01T00:00:00Z"),
            ..input()
        },
        "--at time is in the past: 2020-01-01T00:00:00Z",
    );
    refused(
        &f,
        AddInput {
            rel_in: some("5m"),
            command_secrets: vec!["A".into()],
            ..input()
        },
        "--secret requires --command.",
    );
    refused(
        &f,
        AddInput {
            rel_in: some("5m"),
            command: some("true"),
            command_secrets: vec!["1BAD".into()],
            ..input()
        },
        "invalid --secret name: 1BAD",
    );
    refused(
        &f,
        AddInput {
            every: some("1h"),
            count: Some(-1.0),
            ..input()
        },
        "--count must be >= 1",
    );
    refused(
        &f,
        AddInput {
            every: some("1h"),
            rel_for: some("soon"),
            ..input()
        },
        "--for invalid duration \"soon\" — use format like 10m, 5h, 2d, 1w",
    );
    refused(
        &f,
        AddInput {
            rel_in: some("5m"),
            group: some("telegram:12"),
            ..input()
        },
        "--group: not a PhantomChat group: telegram:12",
    );
    assert!(f.rows().is_empty());
}

// The host process is not a turn; an untrusted turn's tool call must still be
// refused on the env the TURN carries.
fn parsed(line: &str) -> Option<AddInput> {
    let argv: Vec<String> = line.split(' ').map(String::from).collect();
    cli_input(&crate::cli::parse_args(&argv, crate::tasks::ADD_ARGS).unwrap())
}

#[test]
fn the_cli_takes_one_secret_flag_per_env_var() {
    let secrets = |line: &str| parsed(line).map(|i| i.command_secrets);
    let names = |v: &[&str]| Some(v.iter().map(|s| s.to_string()).collect::<Vec<_>>());
    let base = "check poll --every 1h --command /bin/poll";
    assert_eq!(secrets(base), names(&[]));
    assert_eq!(secrets(&format!("{base} --secret A")), names(&["A"]));
    assert_eq!(
        secrets(&format!("{base} --secret A --secret=B --secret C_KEY")),
        names(&["A", "B", "C_KEY"])
    );
}

/// Every argv shape the command takes ends in an input or in a reason: a bare
/// `None` would reach the user as "stopped without giving a reason".
#[test]
fn the_cli_reads_what_the_command_tree_parsed() {
    let base = AddInput {
        prompt: "p".into(),
        description: "d".into(),
        rel_in: some("10m"),
        ..AddInput::default()
    };
    let same = [
        "p d extra --in 10m",
        "p d --in 10m --bogus",
        "p d --in=10m --no-trusted --no-persona --no-group --no-secret --no-command",
    ];
    for line in same {
        assert_eq!(parsed(line), Some(base.clone()), "{line}");
    }
    let numeric = parsed("123 007 --in 10m").unwrap();
    assert_eq!((&*numeric.prompt, &*numeric.description), ("123", "007"));
    // Empty is not absent: `--command ""` and `--group ""` are refused later.
    let empty = parsed("p d --in 10m --persona= --command= --group=").unwrap();
    assert_eq!(empty.persona, some(""));
    assert_eq!((empty.command, empty.group), (some(""), some("")));
    let count = |v: &str| {
        parsed(&format!("p d --every 1h --count {v}"))
            .unwrap()
            .count
    };
    assert_eq!(count("3"), Some(3.0));
    assert_eq!(count("0x10"), Some(16.0));
    assert!(count("abc").unwrap().is_nan());

    for name in [
        "schedule", "in", "at", "every", "until", "count", "for", "command", "group", "persona",
    ] {
        assert_eq!(parsed(&format!("p d --{name} 1 --{name} 2")), None);
        assert_eq!(
            resolve::take_failure(),
            Some(format!("--{name} takes one value"))
        );
    }
}

#[test]
fn trusted_and_group_are_refused_on_the_callers_env() {
    let f = Fixture::new("tier");
    let trusted = AddInput {
        rel_in: some("5m"),
        trusted: true,
        ..input()
    };
    let group = AddInput {
        rel_in: some("5m"),
        group: some("abc"),
        ..input()
    };
    for env in [
        vec![("PHANTOMBOT_CONVERSATION", "tick:1")],
        vec![("PHANTOMBOT_TURN_ID", "t"), ("PHANTOMBOT_TRUSTED", "0")],
        vec![
            ("PHANTOMBOT_SECURITY_SESSION", "s"),
            ("PHANTOMBOT_TRUSTED", "1"),
        ],
        vec![
            ("PHANTOMBOT_COMMAND_TASK", "1"),
            ("PHANTOMBOT_TRUSTED", "1"),
        ],
    ] {
        for (i, flag) in [(&trusted, "--trusted"), (&group, "--group")] {
            let (code, out, err) = f.add_env(i, &env);
            assert_eq!((code, out.as_str()), (Some(2), ""), "{env:?}");
            assert!(err.starts_with(&format!("{flag} refused: ")), "{err}");
        }
    }
    assert!(f.rows().is_empty());
}

#[test]
fn group_references_normalise_like_group_conversation() {
    for (raw, want) in [
        ("abc", Some("phantomchat:group:abc")),
        (" phantomchat:group:abc ", Some("phantomchat:group:abc")),
        ("phantomchat:group:", None),
        ("phantomchat:dm:abc", None),
        ("a b", None),
        ("a/b", None),
        ("", None),
    ] {
        assert_eq!(group_conversation(raw).as_deref(), want, "{raw:?}");
    }
}

mod creates {
    use super::*;

    #[test]
    fn a_one_off_writes_the_row_the_commitment_and_the_echo() {
        let f = Fixture::new("oneoff");
        let (code, out, err) = f.add(&AddInput {
            rel_in: some("10m"),
            ..input()
        });
        assert_eq!((code, err.as_str()), (Some(0), ""));
        let t = &f.rows()[0];
        assert_eq!(t.prompt, "-check mail");
        assert_eq!(
            (t.one_off, t.next_run_at, t.created_at),
            (true, T0 + 600_000, T0)
        );
        assert_eq!(t.next_review_at, T0 + 30 * 86_400_000);
        assert_eq!(t.created_by, "cli");
        let local = format_local(T0 + 600_000);
        assert_eq!(
            out,
            format!(
                "task {} scheduled\n  description: mail check\n  fires at:    {local} (2026-12-18T10:13:00.000Z)\n  type:        one-off\n",
                t.id
            )
        );
        let db = rusqlite::Connection::open(&f.db).unwrap();
        let row: (String, String, String) = db
            .query_row(
                "SELECT date, content, source FROM journal_entries",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(
            row,
            (
                "2026-12-18".into(),
                format!(
                    "task {}: mail check — fires 2026-12-18T10:13:00.000Z (one-off)",
                    t.id
                ),
                "task".into()
            )
        );
    }

    #[test]
    fn a_recurring_command_task_keeps_its_secrets_and_expiry() {
        let f = Fixture::new("command");
        let (code, out, _) = f.add(&AddInput {
            every: some("10m"),
            count: Some(3.0),
            command: some(" /bin/poll "),
            command_secrets: vec!["A".into(), " A ".into(), "B".into()],
            ..input()
        });
        assert_eq!(code, Some(0));
        let t = &f.rows()[0];
        assert_eq!(t.schedule, "*/10 * * * *");
        assert_eq!(t.next_run_at, T0 + 7 * 60_000);
        assert_eq!(t.next_review_at, T0 + 7 * 86_400_000);
        assert_eq!(t.max_runs, Some(3));
        assert_eq!(t.command.as_deref(), Some("/bin/poll"));
        assert_eq!(t.command_env_names, vec!["A", "B"]);
        assert!(out.contains("  expiry:      3 runs\n"), "{out}");
        assert!(!out.contains("hygiene"), "{out}");
    }

    #[test]
    fn one_loop_per_group_until_replace_takes_over() {
        let f = Fixture::new("group");
        let i = AddInput {
            every: some("10m"),
            trusted: true,
            group: some("abc"),
            ..input()
        };
        let env = [
            ("PHANTOMBOT_CONVERSATION", "phantomchat:group:abc"),
            ("PHANTOMBOT_TRUSTED", "1"),
        ];
        let (code, out, _) = f.add_env(&i, &env);
        assert_eq!(code, Some(0));
        assert!(out.contains("  trust:       trusted (no judge, no sandbox)\n"));
        assert!(out.contains("  delivery:    phantomchat:group:abc (each fire"));
        assert!(out.contains("  hygiene:     no expiry"));
        let first = f.rows()[0].id;
        let row = &f.rows()[0];
        assert!(crate::tasks::format::one_line(row, "h")
            .contains("  type=recur trusted group=phantomchat:group:abc  next="));
        assert!(crate::tasks::format::full(row)
            .contains("\ndelivery:     phantomchat:group:abc\ncreated:"));

        let (code, _, err) = f.add_env(&i, &env);
        assert_eq!(code, Some(2));
        assert_eq!(
            err,
            format!("a task is already bound to phantomchat:group:abc: task {first} (mail check). Cancel it, or pass --replace.\n")
        );

        // A bad request with --replace must not cancel the live loop.
        let bad = AddInput {
            replace: true,
            every: some("nope"),
            ..i.clone()
        };
        assert_eq!(f.add_env(&bad, &env).0, Some(2));
        assert_eq!(f.rows()[0].id, first);

        let (code, out, _) = f.add_env(&AddInput { replace: true, ..i }, &env);
        assert_eq!(code, Some(0));
        assert!(
            out.starts_with(&format!("cancelled task {first} (same group delivery)\n")),
            "{out}"
        );
        let rows = f.rows();
        assert_eq!(rows.len(), 1);
        assert_ne!(rows[0].id, first);
    }

    #[test]
    fn more_than_ninety_days_needs_force() {
        let f = Fixture::new("ninety");
        let i = AddInput {
            every: some("1d"),
            rel_for: some("91d"),
            ..input()
        };
        let (code, _, err) = f.add(&i);
        assert_eq!(code, Some(2));
        assert!(
            err.starts_with("recurring duration exceeds 90 days (ends "),
            "{err}"
        );
        let forced = AddInput {
            force_long_running: true,
            ..i
        };
        assert_eq!(f.add(&forced).0, Some(0));
    }

    #[test]
    fn a_bad_schedule_or_an_impossible_date_is_refused() {
        let f = Fixture::new("badcron");
        let refused = |i: AddInput, want: &str| {
            let (code, _, err) = f.add(&i);
            assert_eq!((code, err.as_str()), (Some(2), want));
        };
        refused(
            AddInput {
                schedule: some("61 * * * *"),
                ..input()
            },
            "task add failed: bad cron: Constraint error, got value 61 expected range 0-59\n",
        );
        refused(
            AddInput {
                rel_in: some("99999999w"),
                ..input()
            },
            "too far in the future: 99999999w\n",
        );
        assert!(f.rows().is_empty());
    }
}
