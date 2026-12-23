//! The production [`PbotActionRunner`] behind the `pbot_*` tools — the action
//! layer `src/pbot/tools.ts` calls (`runMemorySearch`, `runVaultSet`,
//! `runTaskAdd`, …), item 8 of the #861 frozen target.
//!
//! Every `pbot_*` handler in [`crate::pbot_tools`] validates its arguments and
//! hands a typed request to [`PbotActionRunner`]. This module is the runner a
//! live host gives them (the `phantombot mcp proxy` stdio server and the
//! native harness): it never touches a store and never shells out — it builds
//! the CLI command line for the request, calls the very same native action
//! entry point the CLI command calls, and collects that action's stdout /
//! stderr back into an [`Outcome`] through [`crate::vault::capture_output`].
//! One action layer, so the tool route and the CLI route cannot drift.
//!
//! What is native today: memory (`search`, `get`, `list`, `capture`,
//! `drawers`), vault (`list`, `get`, `set`, `unset`, `exec`), task (`add`,
//! `list`, `show`, `cancel`, `log`) and mcp (`search`, `describe`, `call`,
//! `list`, `add`, `remove`). The remaining four areas land with their own
//! items — notify (item 10), browser (item 11), group + device (item 13) —
//! and answer [`not_native`] until then. A request the native action itself
//! declines (a shape it would hand over to TypeScript today: a sandboxed
//! session, a persona dir that is missing, a value the CLI parser must read
//! itself) answers the same way, keeping whatever the action printed.
//!
//! The argv builders mirror `src/pbot/tools.ts`: the same flags, the same
//! document order, the same defaults (`list` defaults its path to `.`, a
//! `limit` of absent stays absent, …).

use crate::pbot_tools::{
    BrowserArgs, DeviceArgs, GroupArgs, McpArgs, MemoryArgs, NotifyArgs, Outcome, PbotActionRunner,
    PbotContext, TaskArgs, VaultArgs,
};
use crate::vault;

/// The shared action area a request runs in (the CLI command name).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Area {
    Memory,
    Vault,
    Task,
    Mcp,
    Notify,
    Browser,
    Device,
    Group,
}

impl Area {
    /// The CLI command the area's actions live under.
    pub fn command(self) -> &'static str {
        match self {
            Area::Memory => "memory",
            Area::Vault => "vault",
            Area::Task => "task",
            Area::Mcp => "mcp",
            Area::Notify => "notify",
            Area::Browser => "browser",
            Area::Device => "device",
            Area::Group => "group",
        }
    }
}

/// Where one runner call's native execution goes. The production backend
/// ([`NativeBackend`]) calls the ported CLI action entry points in process; a
/// test backend records the argv.
pub trait ActionBackend {
    /// Run one native action. `argv[0]` is the command name (`memory`,
    /// `vault`, `task`, `mcp`) and the rest its arguments — exactly what a
    /// user types after `phantombot`. `None` = the native action declines
    /// this shape (its hand-over to the TypeScript engine).
    fn run(&mut self, area: Area, argv: &[String]) -> Option<i32>;
}

/// The live backend: the ported action entry points, in process.
pub struct NativeBackend;

impl ActionBackend for NativeBackend {
    fn run(&mut self, area: Area, argv: &[String]) -> Option<i32> {
        let (command, rest) = argv.split_first()?;
        match area {
            Area::Memory => {
                if command != "memory" {
                    return None;
                }
                // `memory capture` is behind the contract route at the front
                // door only (`memory::run`); the action itself is native.
                if rest.first().map(String::as_str) == Some("capture") {
                    crate::memory::capture::run(&rest[1..])
                } else {
                    crate::memory::run(rest)
                }
            }
            Area::Vault => crate::vault::run(rest),
            Area::Task => {
                if command != "task" {
                    return None;
                }
                // `task add` / `task cancel` are the R2 writes behind the
                // contract route at the front door; call the actions directly.
                match rest.first().map(String::as_str) {
                    Some(sub @ ("add" | "cancel")) => crate::tasks::native_write(sub, &rest[1..]),
                    _ => crate::tasks::run(rest),
                }
            }
            Area::Mcp => crate::mcp::run(rest),
            Area::Notify | Area::Browser | Area::Device | Area::Group => None,
        }
    }
}

/// The answer for a request the native engine does not handle yet.
pub fn not_native(area: Area) -> Outcome {
    Outcome {
        code: 1,
        out: String::new(),
        err: format!(
            "phantombot {}: this request is not handled natively yet\n",
            area.command()
        ),
        error: None,
    }
}

/// The production `PbotActionRunner` over an [`ActionBackend`].
pub struct NativeRunner<B = NativeBackend> {
    backend: B,
}

impl NativeRunner<NativeBackend> {
    pub fn new() -> Self {
        Self {
            backend: NativeBackend,
        }
    }
}

impl Default for NativeRunner<NativeBackend> {
    fn default() -> Self {
        Self::new()
    }
}

impl<B: ActionBackend> NativeRunner<B> {
    pub fn with_backend(backend: B) -> Self {
        Self { backend }
    }

    /// Run one native action with its output captured.
    fn exec(&mut self, area: Area, argv: Vec<String>) -> Outcome {
        let backend = &mut self.backend;
        let (code, out, err) = vault::capture_output(|| backend.run(area, &argv));
        match code {
            Some(code) => Outcome {
                code,
                out,
                err,
                error: None,
            },
            None => {
                let message = not_native(area);
                Outcome {
                    code: message.code,
                    out,
                    err: if err.is_empty() {
                        message.err
                    } else {
                        format!("{err}{}", message.err)
                    },
                    error: None,
                }
            }
        }
    }

    fn memory_argv(args: &MemoryArgs, ctx: &PbotContext) -> Vec<String> {
        let mut argv: Vec<String> = vec!["memory".into(), args.action.clone()];
        match args.action.as_str() {
            "search" => {
                argv.push(args.query.clone().unwrap_or_default());
                push_option(&mut argv, "persona", &ctx.persona);
                push_option(&mut argv, "scope", &args.scope);
                if let Some(n) = args.limit {
                    push_flag(&mut argv, "limit", &js_num(n));
                }
            }
            "get" => {
                push_option(&mut argv, "persona", &ctx.persona);
                end_positionals(&mut argv);
                argv.push(args.path.clone().unwrap_or_default());
            }
            "list" => {
                push_option(&mut argv, "persona", &ctx.persona);
                end_positionals(&mut argv);
                argv.push(args.path.clone().unwrap_or_else(|| ".".into()));
            }
            "capture" => {
                argv.push(args.text.clone().unwrap_or_default());
                for tag in &args.tags {
                    push_flag(&mut argv, "tag", tag);
                }
                push_option(&mut argv, "persona", &ctx.persona);
                push_option(&mut argv, "conversation", &ctx.conversation);
            }
            _ => {
                // drawers
                push_option(&mut argv, "persona", &ctx.persona);
                push_option(&mut argv, "kind", &args.kind);
                if let Some(n) = args.limit {
                    push_flag(&mut argv, "limit", &js_num(n));
                }
                push_option(&mut argv, "file", &args.file);
                push_option(&mut argv, "discharge", &args.discharge);
                push_option(&mut argv, "expire", &args.expire);
            }
        }
        argv
    }

    fn vault_argv(args: &VaultArgs, ctx: &PbotContext) -> Vec<String> {
        let mut argv: Vec<String> = vec!["vault".into(), args.action.clone()];
        match args.action.as_str() {
            "list" => {
                push_option(&mut argv, "persona", &ctx.persona);
            }
            "get" | "unset" => {
                push_option(&mut argv, "persona", &ctx.persona);
                end_positionals(&mut argv);
                argv.push(args.name.clone().unwrap_or_default());
            }
            "set" => {
                push_option(&mut argv, "persona", &ctx.persona);
                end_positionals(&mut argv);
                argv.push(args.name.clone().unwrap_or_default());
                argv.push(args.value.clone().unwrap_or_default());
            }
            _ => {
                // exec
                if !args.secrets.is_empty() {
                    push_flag(&mut argv, "secrets", &args.secrets.join(","));
                }
                if let Some(n) = args.timeout_s {
                    push_flag(&mut argv, "timeout", &js_num(n));
                }
                push_option(&mut argv, "persona", &ctx.persona);
                end_positionals(&mut argv);
                argv.push(args.command.clone().unwrap_or_default());
            }
        }
        argv
    }

    fn task_argv(args: &TaskArgs, ctx: &PbotContext) -> Vec<String> {
        let mut argv: Vec<String> = vec!["task".into(), args.action.clone()];
        match args.action.as_str() {
            "add" => {
                argv.push(args.prompt.clone().unwrap_or_default());
                argv.push(args.description.clone().unwrap_or_default());
                push_option(&mut argv, "in", &args.rel_in);
                push_option(&mut argv, "at", &args.abs_at);
                push_option(&mut argv, "every", &args.every);
                push_option(&mut argv, "until", &args.until);
                if let Some(n) = args.count {
                    push_flag(&mut argv, "count", &js_num(n));
                }
                push_option(&mut argv, "for", &args.rel_for);
                push_option(&mut argv, "command", &args.command);
                for secret in &args.secrets {
                    push_flag(&mut argv, "secret", secret);
                }
                if args.trusted {
                    argv.push("--trusted".into());
                }
                push_option(&mut argv, "group", &args.group);
                if args.replace {
                    argv.push("--replace".into());
                }
                push_option(&mut argv, "persona", &ctx.persona);
            }
            "list" => {
                push_option(&mut argv, "persona", &ctx.persona);
                if args.include_inactive {
                    argv.push("--all".into());
                }
            }
            _ => {
                // show / cancel / log
                push_option(&mut argv, "persona", &ctx.persona);
                end_positionals(&mut argv);
                argv.push(js_num(args.id.unwrap_or_default()));
            }
        }
        argv
    }

    fn mcp_argv(args: &McpArgs, ctx: &PbotContext) -> Vec<String> {
        let mut argv: Vec<String> = vec!["mcp".into(), args.action.clone()];
        match args.action.as_str() {
            "search" => {
                push_option(&mut argv, "persona", &ctx.persona);
                end_positionals(&mut argv);
                argv.push(args.query.clone().unwrap_or_default());
            }
            "describe" => {
                push_option(&mut argv, "persona", &ctx.persona);
                end_positionals(&mut argv);
                argv.push(args.server.clone().unwrap_or_default());
            }
            "call" => {
                push_flag(&mut argv, "args", &args.args_json);
                push_option(&mut argv, "persona", &ctx.persona);
                end_positionals(&mut argv);
                argv.push(args.server.clone().unwrap_or_default());
                argv.push(args.tool.clone().unwrap_or_default());
            }
            "list" => {
                push_option(&mut argv, "persona", &ctx.persona);
            }
            "remove" => {
                if args.purge {
                    argv.push("--purge".into());
                }
                push_option(&mut argv, "persona", &ctx.persona);
                end_positionals(&mut argv);
                argv.push(args.server.clone().unwrap_or_default());
            }
            _ => {
                // add
                let o = &args.options;
                if o.stdio {
                    argv.push("--stdio".into());
                }
                if o.http {
                    argv.push("--http".into());
                }
                push_option(&mut argv, "command", &o.command);
                push_option(&mut argv, "args", &o.args);
                push_option(&mut argv, "url", &o.url);
                push_option(&mut argv, "env-secret", &o.env_secret);
                push_option(&mut argv, "value-ref", &o.value_ref);
                push_option(&mut argv, "header", &o.header);
                push_option(&mut argv, "header-prefix", &o.header_prefix);
                if o.oauth {
                    argv.push("--oauth".into());
                }
                push_option(&mut argv, "token-ref", &o.token_ref);
                push_option(&mut argv, "scopes", &o.scopes);
                push_option(&mut argv, "note", &o.note);
                if o.dry_run {
                    argv.push("--dry-run".into());
                }
                push_option(&mut argv, "persona", &ctx.persona);
                end_positionals(&mut argv);
                argv.push(args.server.clone().unwrap_or_default());
            }
        }
        argv
    }
}

impl<B: ActionBackend> PbotActionRunner for NativeRunner<B> {
    fn memory(&mut self, args: MemoryArgs, ctx: &PbotContext) -> Outcome {
        let argv = Self::memory_argv(&args, ctx);
        self.exec(Area::Memory, argv)
    }

    fn vault(&mut self, args: VaultArgs, ctx: &PbotContext) -> Outcome {
        let argv = Self::vault_argv(&args, ctx);
        self.exec(Area::Vault, argv)
    }

    fn task(&mut self, args: TaskArgs, ctx: &PbotContext) -> Outcome {
        let argv = Self::task_argv(&args, ctx);
        self.exec(Area::Task, argv)
    }

    fn mcp(&mut self, args: McpArgs, ctx: &PbotContext) -> Outcome {
        let argv = Self::mcp_argv(&args, ctx);
        self.exec(Area::Mcp, argv)
    }

    fn notify(&mut self, _args: NotifyArgs, _ctx: &PbotContext) -> Outcome {
        not_native(Area::Notify)
    }

    fn browser(&mut self, _args: BrowserArgs, _ctx: &PbotContext) -> Outcome {
        not_native(Area::Browser)
    }

    fn device(&mut self, _args: DeviceArgs, _ctx: &PbotContext) -> Outcome {
        not_native(Area::Device)
    }

    fn group(&mut self, _args: GroupArgs, _ctx: &PbotContext) -> Outcome {
        not_native(Area::Group)
    }
}

/// `--name=value`: the inline form, so a value that starts with `-` is never
/// read as the next flag.
fn push_flag(argv: &mut Vec<String>, name: &str, value: &str) {
    argv.push(format!("--{name}={value}"));
}

fn push_option(argv: &mut Vec<String>, name: &str, value: &Option<String>) {
    if let Some(v) = value {
        push_flag(argv, name, v);
    }
}

/// citty's `--`: everything after it is a positional, even a value that looks
/// like a flag.
fn end_positionals(argv: &mut Vec<String>) {
    argv.push("--".into());
}

/// JS `String(n)` for the finite numbers a tool argument carries (task ids,
/// limits, timeouts): whole numbers print as integers.
fn js_num(n: f64) -> String {
    if n.fract() == 0.0 && n.abs() < 1e15 {
        format!("{}", n as i64)
    } else {
        format!("{n}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pbot_tools::{pbot_context_from_env, run_pbot_memory, run_pbot_tool, PbotResult};
    use serde_json::{json, Value};
    use std::cell::RefCell;
    use std::rc::Rc;

    type Calls = Rc<RefCell<Vec<(Area, Vec<String>)>>>;

    /// Records every call's argv and answers with a canned exit code
    /// (`< 0` = the native action declined, its hand-over).
    #[derive(Clone)]
    struct Recording {
        calls: Calls,
        answer: i32,
    }

    impl Recording {
        fn ok() -> Self {
            Self {
                calls: Rc::new(RefCell::new(Vec::new())),
                answer: 0,
            }
        }
        fn declining() -> Self {
            Self {
                calls: Rc::new(RefCell::new(Vec::new())),
                answer: -1,
            }
        }
        fn calls(&self) -> Vec<(Area, Vec<String>)> {
            self.calls.borrow().clone()
        }
    }

    impl ActionBackend for Recording {
        fn run(&mut self, area: Area, argv: &[String]) -> Option<i32> {
            self.calls.borrow_mut().push((area, argv.to_vec()));
            if self.answer < 0 {
                None
            } else {
                Some(self.answer)
            }
        }
    }

    fn ctx() -> PbotContext {
        pbot_context_from_env(
            &[
                ("PHANTOMBOT_PERSONA".to_string(), "robbie".to_string()),
                ("PHANTOMBOT_CONVERSATION".to_string(), "tick:1".to_string()),
            ]
            .into_iter()
            .collect(),
        )
    }

    /// Run one real `pbot_*` tool call through a recording backend; the
    /// handler's validation and the runner's argv are both under test.
    fn record(tool: &str, args: Value) -> (Vec<(Area, Vec<String>)>, PbotResult) {
        let rec = Recording::ok();
        let mut runner = NativeRunner::with_backend(rec.clone());
        let c = ctx();
        let result = run_pbot_tool(tool, &args, &c, &mut runner);
        (rec.calls(), result)
    }

    fn one_argv(tool: &str, args: Value) -> Vec<String> {
        let (calls, result) = record(tool, args);
        assert!(!result.is_error, "{}", result.text);
        assert_eq!(calls.len(), 1);
        calls[0].1.clone()
    }

    #[test]
    fn memory_search_argv_matches_the_ts_call() {
        let got = one_argv(
            "pbot_memory",
            json!({"action":"search","query":"vault rotation","scope":"kb","limit":8}),
        );
        assert_eq!(
            got,
            vec![
                "memory",
                "search",
                "vault rotation",
                "--persona=robbie",
                "--scope=kb",
                "--limit=8"
            ]
        );
    }

    #[test]
    fn memory_get_and_list_pass_persona_and_default_the_path() {
        let got = one_argv("pbot_memory", json!({"action":"get","path":"kb/x.md"}));
        assert_eq!(
            got,
            vec!["memory", "get", "--persona=robbie", "--", "kb/x.md"]
        );
        let got = one_argv("pbot_memory", json!({"action":"list"}));
        assert_eq!(got, vec!["memory", "list", "--persona=robbie", "--", "."]);
    }

    #[test]
    fn memory_capture_repeats_the_tag_flag_and_carries_the_conversation() {
        let got = one_argv(
            "pbot_memory",
            json!({"action":"capture","text":"a fact","tags":["decision","lesson"]}),
        );
        assert_eq!(
            got,
            vec![
                "memory",
                "capture",
                "a fact",
                "--tag=decision",
                "--tag=lesson",
                "--persona=robbie",
                "--conversation=tick:1"
            ]
        );
    }

    #[test]
    fn memory_drawers_argv_matches_the_ts_call() {
        let got = one_argv(
            "pbot_memory",
            json!({"action":"drawers","kind":"commitments","limit":3}),
        );
        assert_eq!(
            got,
            vec![
                "memory",
                "drawers",
                "--persona=robbie",
                "--kind=commitments",
                "--limit=3"
            ]
        );
    }

    #[test]
    fn vault_set_puts_the_value_after_end_of_flags() {
        let got = one_argv(
            "pbot_vault",
            json!({"action":"set","name":"GITHUB_TOKEN","value":"-looks-like-a-flag"}),
        );
        assert_eq!(
            got,
            vec![
                "vault",
                "set",
                "--persona=robbie",
                "--",
                "GITHUB_TOKEN",
                "-looks-like-a-flag"
            ]
        );
    }

    #[test]
    fn vault_get_list_unset_and_exec_match_the_ts_call() {
        assert_eq!(
            one_argv("pbot_vault", json!({"action":"get","name":"A"})),
            vec!["vault", "get", "--persona=robbie", "--", "A"]
        );
        assert_eq!(
            one_argv("pbot_vault", json!({"action":"list"})),
            vec!["vault", "list", "--persona=robbie"]
        );
        assert_eq!(
            one_argv("pbot_vault", json!({"action":"unset","name":"A"})),
            vec!["vault", "unset", "--persona=robbie", "--", "A"]
        );
        assert_eq!(
            one_argv(
                "pbot_vault",
                json!({"action":"exec","secrets":["A","B"],"command":"echo hi","timeout_s":30})
            ),
            vec![
                "vault",
                "exec",
                "--secrets=A,B",
                "--timeout=30",
                "--persona=robbie",
                "--",
                "echo hi"
            ]
        );
    }

    #[test]
    fn task_add_carries_every_schedule_flag_in_order() {
        let got = one_argv(
            "pbot_task",
            json!({
                "action":"add",
                "prompt":"check the deploy",
                "description":"deploy check",
                "every":"10m",
                "count":3,
                "secrets":["API_TOKEN"],
                "trusted":true,
                "group":"phantomchat:group:abc",
                "replace":true
            }),
        );
        assert_eq!(
            got,
            vec![
                "task",
                "add",
                "check the deploy",
                "deploy check",
                "--every=10m",
                "--count=3",
                "--secret=API_TOKEN",
                "--trusted",
                "--group=phantomchat:group:abc",
                "--replace",
                "--persona=robbie"
            ]
        );
    }

    #[test]
    fn task_list_show_cancel_and_log_match_the_ts_call() {
        assert_eq!(
            one_argv(
                "pbot_task",
                json!({"action":"list","include_inactive":true})
            ),
            vec!["task", "list", "--persona=robbie", "--all"]
        );
        for action in ["show", "cancel", "log"] {
            assert_eq!(
                one_argv("pbot_task", json!({"action":action,"id":2846})),
                vec!["task", action, "--persona=robbie", "--", "2846"]
            );
        }
    }

    #[test]
    fn mcp_call_passes_the_args_json_inline() {
        let got = one_argv(
            "pbot_mcp",
            json!({"action":"call","server":"odoo","tool":"search_read","args":{"model":"res.partner"}}),
        );
        assert_eq!(
            got,
            vec![
                "mcp",
                "call",
                "--args={\"model\":\"res.partner\"}",
                "--persona=robbie",
                "--",
                "odoo",
                "search_read"
            ]
        );
    }

    #[test]
    fn mcp_search_describe_list_and_remove_match_the_ts_call() {
        assert_eq!(
            one_argv(
                "pbot_mcp",
                json!({"action":"search","query":"odoo invoice"})
            ),
            vec!["mcp", "search", "--persona=robbie", "--", "odoo invoice"]
        );
        assert_eq!(
            one_argv("pbot_mcp", json!({"action":"describe","server":"odoo"})),
            vec!["mcp", "describe", "--persona=robbie", "--", "odoo"]
        );
        assert_eq!(
            one_argv("pbot_mcp", json!({"action":"list"})),
            vec!["mcp", "list", "--persona=robbie"]
        );
        assert_eq!(
            one_argv(
                "pbot_mcp",
                json!({"action":"remove","server":"odoo","purge":true})
            ),
            vec!["mcp", "remove", "--purge", "--persona=robbie", "--", "odoo"]
        );
    }

    #[test]
    fn mcp_add_maps_every_option_to_its_flag() {
        let got = one_argv(
            "pbot_mcp",
            json!({
                "action":"add",
                "server":"github",
                "options":{"http":true,"url":"https://x/mcp","oauth":true,"tokenRef":"GITHUB_TOKEN","scopes":"repo","note":"n","dryRun":true}
            }),
        );
        assert_eq!(
            got,
            vec![
                "mcp",
                "add",
                "--http",
                "--url=https://x/mcp",
                "--oauth",
                "--token-ref=GITHUB_TOKEN",
                "--scopes=repo",
                "--note=n",
                "--dry-run",
                "--persona=robbie",
                "--",
                "github"
            ]
        );
    }

    #[test]
    fn a_declined_action_keeps_its_output_and_names_the_missing_native_path() {
        let rec = Recording::declining();
        let mut runner = NativeRunner::with_backend(rec.clone());
        let c = ctx();
        let result = run_pbot_memory(&json!({"action":"search","query":"x"}), &c, &mut runner);
        assert!(result.is_error);
        assert!(
            result.text.contains("phantombot memory:"),
            "{}",
            result.text
        );
        assert!(result.text.contains("not handled natively yet"));
    }

    #[test]
    fn a_stub_area_answers_not_native_without_calling_the_backend() {
        for (tool, args, command) in [
            (
                "pbot_notify",
                json!({"action":"send","message":"hi"}),
                "notify",
            ),
            (
                "pbot_browser",
                json!({"action":"read","session":"s"}),
                "browser",
            ),
            ("pbot_device", json!({"action":"list"}), "device"),
            (
                "pbot_group",
                json!({"action":"post","message":"hi"}),
                "group",
            ),
        ] {
            let rec = Recording::ok();
            let mut runner = NativeRunner::with_backend(rec.clone());
            let c = ctx();
            let result = run_pbot_tool(tool, &args, &c, &mut runner);
            assert!(result.is_error, "{tool}: {}", result.text);
            assert!(
                result.text.contains(&format!("phantombot {command}:")),
                "{tool}: {}",
                result.text
            );
            assert!(rec.calls().is_empty(), "{tool} reached the backend");
        }
    }

    #[test]
    fn the_live_backend_answer_for_an_area_it_does_not_own_is_none() {
        // The live backend (which reads the host, never a fixture) is only
        // called for the areas it owns and only with its own command name;
        // anything else is a decline with no host access at all.
        let mut backend = NativeBackend;
        for area in [Area::Notify, Area::Browser, Area::Device, Area::Group] {
            assert_eq!(
                backend.run(area, &["no-such-command".to_string()]),
                None,
                "{area:?}"
            );
        }
        assert_eq!(backend.run(Area::Memory, &[]), None);
        assert_eq!(
            backend.run(Area::Memory, &["vault".to_string(), "list".to_string()]),
            None
        );
    }

    #[test]
    fn capturable_output_reaches_the_tool_result() {
        // The capture seam itself: a backend action that prints through the
        // shared sink (the action layer's `out` / `err`) is returned as the
        // tool's text, exit 0 = ok, non-zero = isError.
        struct Prints;
        impl ActionBackend for Prints {
            fn run(&mut self, _area: Area, _argv: &[String]) -> Option<i32> {
                vault::out("line one\n");
                vault::err("warn\n");
                Some(0)
            }
        }
        let mut runner = NativeRunner::with_backend(Prints);
        let c = ctx();
        let result = run_pbot_memory(&json!({"action":"list"}), &c, &mut runner);
        assert!(!result.is_error);
        assert_eq!(result.text, "line one\nwarn");

        struct Fails;
        impl ActionBackend for Fails {
            fn run(&mut self, _area: Area, _argv: &[String]) -> Option<i32> {
                vault::err("boom\n");
                Some(2)
            }
        }
        let mut runner = NativeRunner::with_backend(Fails);
        let result = run_pbot_memory(&json!({"action":"list"}), &c, &mut runner);
        assert!(result.is_error);
        assert_eq!(result.text, "boom");
    }
}
