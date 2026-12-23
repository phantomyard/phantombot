//! The production [`PbotActionRunner`] behind the `pbot_*` tools — the action
//! layer `src/pbot/tools.ts` calls (`runMemorySearch`, `runVaultSet`,
//! `runTaskAdd`, …), item 8 of the #861 frozen target.
//!
//! Every `pbot_*` handler in [`crate::pbot_tools`] validates its arguments and
//! hands a typed request to [`PbotActionRunner`]. This module is the runner a
//! live host gives them (the `phantombot mcp proxy` stdio server and the
//! native harness): it never touches a store itself and never shells out — it
//! calls the very same native action entry point the CLI command calls and
//! collects that action's stdout / stderr back into an [`Outcome`] through
//! [`crate::vault::capture_output`]. One action layer, so the tool route and
//! the CLI route cannot drift.
//!
//! Two shapes of call. Requests that carry free text (memory `search` and
//! `capture`, task `add`, notify, browser, device, group) or need the turn's
//! env (task `add`, vault `exec`) go in typed. The rest go in as the CLI's
//! argv, mirroring `src/pbot/tools.ts`: the same flags and the same defaults
//! (`list` defaults its path to `.`, an absent `limit` stays absent, …).
//!
//! Every action is native. A request the action itself declines — a sandboxed
//! session, a date or a zone Rust cannot print exactly
//! ([`crate::localtime`], [`crate::schedule`]) — answers [`not_native`],
//! keeping whatever the action printed.

use crate::browser_cli::{run_browser, BrowserRun};
use crate::browser_worker::live_browser_call;
use crate::channels::phantomchat::group_requests::GroupAction;
use crate::channels::phantomchat::local_tools::DEFAULT_GRACE;
use crate::device::{run_device_call, run_device_list, DeviceCall, DeviceInput};
use crate::group::{run_group, run_group_post, GroupInput, GroupPostInput};
use crate::memory::capture::Capture;
use crate::memory::SearchInput;
use crate::pbot_tools::{
    BrowserArgs, DeviceArgs, GroupArgs, McpArgs, MemoryArgs, NotifyArgs, Outcome, PbotActionRunner,
    PbotContext, TaskArgs, VaultArgs,
};
use crate::tasks::add::AddInput;
use crate::vault;
use serde_json::{json, Value};
use std::collections::BTreeMap;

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

    /// `runMemorySearch`, index refresh included. Typed, like the two below: a
    /// query, note or prompt is free text, and the CLI parser declines text
    /// that looks like a number or a flag.
    fn memory_search(&mut self, input: &SearchInput) -> Option<i32>;

    /// `runMemoryCapture`.
    fn memory_capture(&mut self, input: &Capture) -> Option<i32>;

    /// `runTaskAdd`. `env` is the TURN's env ([`PbotContext::env`]): the
    /// `trusted` / `group` refusals read the turn's tier from it, and the
    /// host process's own env does not carry that tier.
    fn task_add(&mut self, input: &AddInput, env: &BTreeMap<String, String>) -> Option<i32>;

    /// `runVaultExec`. `env` is the turn's env here too: the command it runs
    /// must see the turn's tier, or `phantombot task add --trusted` inside an
    /// untrusted turn is not refused.
    fn vault_exec(
        &mut self,
        args: &VaultArgs,
        persona: Option<&str>,
        env: &BTreeMap<String, String>,
    ) -> Option<i32>;

    /// `runNotify` for `persona`.
    fn notify(&mut self, args: &NotifyArgs, persona: Option<&str>) -> Option<i32>;

    /// `runBrowser`. `request` is the worker's JSON request. This and the two
    /// below take the TURN's env, for the same reason as `task_add`.
    fn browser(&mut self, request: &Value, ctx: &PbotContext) -> Option<i32>;

    /// `runDeviceList` / `runDeviceCall`.
    fn device(&mut self, args: &DeviceArgs, ctx: &PbotContext) -> Option<i32>;

    /// `runGroup` / `runGroupPost`.
    fn group(&mut self, args: &GroupArgs, ctx: &PbotContext) -> Option<i32>;
}

/// Run an action that writes to its own sinks and pass both on to the shared
/// [`vault::out`] / [`vault::err`].
fn sinks(action: impl FnOnce(&mut Vec<u8>, &mut Vec<u8>) -> i32) -> Option<i32> {
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let code = action(&mut out, &mut err);
    vault::out(&String::from_utf8_lossy(&out));
    vault::err(&String::from_utf8_lossy(&err));
    Some(code)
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
                crate::memory::run(rest)
            }
            Area::Vault => crate::vault::run(rest),
            Area::Task => {
                if command != "task" {
                    return None;
                }
                // `task cancel` is behind the contract route at the front door
                // only; call the action directly.
                match rest.first().map(String::as_str) {
                    Some("cancel") => crate::tasks::native_cancel(&rest[1..]),
                    _ => crate::tasks::run(rest),
                }
            }
            Area::Mcp => crate::mcp::run(rest),
            Area::Notify | Area::Browser | Area::Device | Area::Group => None,
        }
    }

    fn memory_search(&mut self, input: &SearchInput) -> Option<i32> {
        crate::memory::search_action(input)
    }

    fn memory_capture(&mut self, input: &Capture) -> Option<i32> {
        crate::memory::capture::capture(input)
    }

    fn task_add(&mut self, input: &AddInput, env: &BTreeMap<String, String>) -> Option<i32> {
        crate::tasks::add::create(input, &|name| env.get(name).cloned())
    }

    fn vault_exec(
        &mut self,
        args: &VaultArgs,
        persona: Option<&str>,
        env: &BTreeMap<String, String>,
    ) -> Option<i32> {
        vault::exec_in_env(
            args.command.as_deref().unwrap_or_default(),
            &args.secrets,
            args.timeout_s,
            persona,
            env,
        )
    }

    fn notify(&mut self, args: &NotifyArgs, persona: Option<&str>) -> Option<i32> {
        let input = crate::notify::RunNotifyInput {
            message: args.message.clone(),
            voice: args.voice.clone(),
            persona: persona.map(str::to_string),
            ..Default::default()
        };
        sinks(|out, err| crate::notify::run_notify(input, out, err))
    }

    fn browser(&mut self, request: &Value, ctx: &PbotContext) -> Option<i32> {
        let input = BrowserRun {
            request: request.clone(),
            persona: ctx.persona.as_deref(),
            config: None,
            env: &ctx.env,
            call: &|root, request| live_browser_call(root, request, None, None),
        };
        sinks(|out, err| run_browser(input, out, err))
    }

    fn device(&mut self, args: &DeviceArgs, ctx: &PbotContext) -> Option<i32> {
        let input = DeviceInput {
            persona: ctx.persona.as_deref(),
            config: None,
            wait_s: None,
            json: args.action == "list",
            env: &ctx.env,
        };
        if args.action == "list" {
            return sinks(|out, err| run_device_list(&input, out, err));
        }
        let call = DeviceCall {
            device: args.device.as_deref().unwrap_or_default(),
            tool: args.tool.as_deref().unwrap_or_default(),
            args: &args.args_json,
            timeout_s: args.timeout_s,
            group: None,
            grace: DEFAULT_GRACE,
            cancel: Default::default(),
            on_signals: false,
        };
        sinks(|out, err| run_device_call(&input, &call, out, err))
    }

    fn group(&mut self, args: &GroupArgs, ctx: &PbotContext) -> Option<i32> {
        let persona = ctx.persona.as_deref();
        let action = match args.action.as_str() {
            "add_member" => GroupAction::AddMember,
            "remove_member" => GroupAction::RemoveMember,
            "rename" => GroupAction::Rename,
            _ => {
                let input = GroupPostInput {
                    message: args.message.as_deref().unwrap_or_default(),
                    group: args.group.as_deref(),
                    persona,
                    env: &ctx.env,
                    config: None,
                };
                return sinks(|out, err| run_group_post(&input, out, err));
            }
        };
        let input = GroupInput {
            action,
            member: args.member.as_deref(),
            title: args.title.as_deref(),
            asked: args.asked,
            group: None,
            persona,
            wait_s: None,
            json: true,
            env: &ctx.env,
            config: None,
        };
        sinks(|out, err| run_group(&input, out, err))
    }
}

/// The `BrowserRequest` the arguments describe; one not given is left out.
fn browser_request(args: &BrowserArgs) -> Value {
    let mut request = json!({ "action": args.action });
    for (key, value) in [
        ("url", &args.url),
        ("selector", &args.selector),
        ("text", &args.text),
        ("key", &args.key),
        ("session", &args.session),
    ] {
        if let Some(v) = value {
            request[key] = json!(v);
        }
    }
    for (key, value) in [
        ("dx", args.dx),
        ("dy", args.dy),
        ("width", args.width),
        ("height", args.height),
    ] {
        // As `JSON.stringify` writes it: 800, never 800.0.
        if let Some(n) = value {
            request[key] = if n.fract() == 0.0 && n.abs() < 9e15 {
                json!(n as i64)
            } else {
                json!(n)
            };
        }
    }
    if let Some(agent) = &args.user_agent {
        request["userAgent"] = json!(agent);
    }
    request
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
        self.captured(area, |backend| backend.run(area, &argv))
    }

    /// One backend call as an [`Outcome`]: its captured output, or the
    /// not-native answer when it declines.
    fn captured(&mut self, area: Area, call: impl FnOnce(&mut B) -> Option<i32>) -> Outcome {
        let backend = &mut self.backend;
        // A reason an earlier command left behind is not this one's.
        vault::resolve::take_failure();
        let (code, out, err) = vault::capture_output(|| call(backend));
        match code {
            Some(code) => Outcome {
                code,
                out,
                err,
                error: None,
            },
            None => {
                let mut message = not_native(area);
                if let Some(why) = vault::resolve::take_failure() {
                    message.err = format!("{why}\n");
                }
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
            _ => {
                // set (exec goes in typed)
                push_option(&mut argv, "persona", &ctx.persona);
                end_positionals(&mut argv);
                argv.push(args.name.clone().unwrap_or_default());
                argv.push(args.value.clone().unwrap_or_default());
            }
        }
        argv
    }

    fn task_argv(args: &TaskArgs, ctx: &PbotContext) -> Vec<String> {
        let mut argv: Vec<String> = vec!["task".into(), args.action.clone()];
        match args.action.as_str() {
            "list" => {
                push_option(&mut argv, "persona", &ctx.persona);
                if args.include_inactive {
                    argv.push("--all".into());
                }
            }
            _ => {
                // show / cancel / log: by id alone, as tools.ts calls them.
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
        match args.action.as_str() {
            "search" => {
                let input = SearchInput {
                    query: args.query.unwrap_or_default(),
                    scope: args.scope,
                    limit: search_limit(args.limit),
                    persona: ctx.persona.clone(),
                };
                self.captured(Area::Memory, |b| b.memory_search(&input))
            }
            "capture" => {
                let input = Capture {
                    text: args.text.unwrap_or_default(),
                    tags: args.tags,
                    persona: ctx.persona.clone(),
                    conversation: ctx.conversation.clone(),
                };
                self.captured(Area::Memory, |b| b.memory_capture(&input))
            }
            _ => {
                let argv = Self::memory_argv(&args, ctx);
                self.exec(Area::Memory, argv)
            }
        }
    }

    fn vault(&mut self, args: VaultArgs, ctx: &PbotContext) -> Outcome {
        if args.action == "exec" {
            return self.captured(Area::Vault, |b| {
                b.vault_exec(&args, ctx.persona.as_deref(), &ctx.env)
            });
        }
        let argv = Self::vault_argv(&args, ctx);
        self.exec(Area::Vault, argv)
    }

    fn task(&mut self, args: TaskArgs, ctx: &PbotContext) -> Outcome {
        if args.action == "add" {
            let input = AddInput {
                prompt: args.prompt.unwrap_or_default(),
                description: args.description.unwrap_or_default(),
                rel_in: args.rel_in,
                abs_at: args.abs_at,
                every: args.every,
                until: args.until,
                count: args.count,
                rel_for: args.rel_for,
                command: args.command,
                command_secrets: args.secrets,
                trusted: args.trusted,
                group: args.group,
                replace: args.replace,
                persona: ctx.persona.clone(),
                ..AddInput::default()
            };
            return self.captured(Area::Task, |b| b.task_add(&input, &ctx.env));
        }
        let argv = Self::task_argv(&args, ctx);
        self.exec(Area::Task, argv)
    }

    fn mcp(&mut self, args: McpArgs, ctx: &PbotContext) -> Outcome {
        let argv = Self::mcp_argv(&args, ctx);
        self.exec(Area::Mcp, argv)
    }

    fn notify(&mut self, args: NotifyArgs, ctx: &PbotContext) -> Outcome {
        self.captured(Area::Notify, |b| b.notify(&args, ctx.persona.as_deref()))
    }

    fn browser(&mut self, args: BrowserArgs, ctx: &PbotContext) -> Outcome {
        self.captured(Area::Browser, |b| b.browser(&browser_request(&args), ctx))
    }

    fn device(&mut self, args: DeviceArgs, ctx: &PbotContext) -> Outcome {
        self.captured(Area::Device, |b| b.device(&args, ctx))
    }

    fn group(&mut self, args: GroupArgs, ctx: &PbotContext) -> Outcome {
        self.captured(Area::Group, |b| b.group(&args, ctx))
    }
}

/// `Math.max(1, Math.min(limit ?? 5, 50))` (memoryIndex.ts), whole numbers.
fn search_limit(limit: Option<f64>) -> usize {
    limit.unwrap_or(5.0).clamp(1.0, 50.0) as usize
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
    use std::cell::RefCell;
    use std::rc::Rc;

    type Calls = Rc<RefCell<Vec<(Area, Vec<String>)>>>;
    type Typed = Rc<RefCell<Vec<Request>>>;

    #[derive(Clone, Debug, PartialEq)]
    enum Request {
        Search(SearchInput),
        Capture(Capture),
        Add(Box<AddInput>, BTreeMap<String, String>),
        Exec(VaultArgs, Option<String>, BTreeMap<String, String>),
        Notify(NotifyArgs, Option<String>),
        Browser(Value),
        Device(DeviceArgs),
        Group(GroupArgs),
    }

    /// Records every call's argv and answers with a canned exit code
    /// (`< 0` = the native action declined, its hand-over).
    #[derive(Clone)]
    struct Recording {
        calls: Calls,
        typed: Typed,
        answer: i32,
    }

    impl Recording {
        fn ok() -> Self {
            Self {
                calls: Rc::new(RefCell::new(Vec::new())),
                typed: Rc::new(RefCell::new(Vec::new())),
                answer: 0,
            }
        }
        fn declining() -> Self {
            Self {
                calls: Rc::new(RefCell::new(Vec::new())),
                typed: Rc::new(RefCell::new(Vec::new())),
                answer: -1,
            }
        }
        fn typed(&mut self, request: Request) -> Option<i32> {
            self.typed.borrow_mut().push(request);
            (self.answer >= 0).then_some(self.answer)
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
        fn memory_search(&mut self, input: &SearchInput) -> Option<i32> {
            self.typed(Request::Search(input.clone()))
        }
        fn memory_capture(&mut self, input: &Capture) -> Option<i32> {
            self.typed(Request::Capture(input.clone()))
        }
        fn task_add(&mut self, input: &AddInput, env: &BTreeMap<String, String>) -> Option<i32> {
            self.typed(Request::Add(Box::new(input.clone()), env.clone()))
        }
        fn vault_exec(
            &mut self,
            args: &VaultArgs,
            persona: Option<&str>,
            env: &BTreeMap<String, String>,
        ) -> Option<i32> {
            self.typed(Request::Exec(
                args.clone(),
                persona.map(str::to_string),
                env.clone(),
            ))
        }
        fn notify(&mut self, args: &NotifyArgs, persona: Option<&str>) -> Option<i32> {
            self.typed(Request::Notify(args.clone(), persona.map(str::to_string)))
        }
        fn browser(&mut self, request: &Value, _: &PbotContext) -> Option<i32> {
            self.typed(Request::Browser(request.clone()))
        }
        fn device(&mut self, args: &DeviceArgs, _: &PbotContext) -> Option<i32> {
            self.typed(Request::Device(args.clone()))
        }
        fn group(&mut self, args: &GroupArgs, _: &PbotContext) -> Option<i32> {
            self.typed(Request::Group(args.clone()))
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

    fn one_typed(tool: &str, args: Value) -> Request {
        let rec = Recording::ok();
        let mut runner = NativeRunner::with_backend(rec.clone());
        let result = run_pbot_tool(tool, &args, &ctx(), &mut runner);
        assert!(!result.is_error, "{}", result.text);
        assert!(rec.calls().is_empty());
        let typed = rec.typed.borrow();
        assert_eq!(typed.len(), 1);
        typed[0].clone()
    }

    fn one_argv(tool: &str, args: Value) -> Vec<String> {
        let (calls, result) = record(tool, args);
        assert!(!result.is_error, "{}", result.text);
        assert_eq!(calls.len(), 1);
        calls[0].1.clone()
    }

    #[test]
    fn memory_search_passes_free_text_and_clamps_the_limit() {
        for (limit, want) in [
            (json!(8), 8),
            (json!(0), 1),
            (json!(500), 50),
            (json!(null), 5),
        ] {
            assert_eq!(
                one_typed(
                    "pbot_memory",
                    json!({"action":"search","query":"-007","scope":"kb","limit":limit})
                ),
                Request::Search(SearchInput {
                    query: "-007".into(),
                    scope: Some("kb".into()),
                    limit: want,
                    persona: Some("robbie".into()),
                })
            );
        }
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
    fn memory_capture_carries_free_text_tags_and_the_conversation() {
        assert_eq!(
            one_typed(
                "pbot_memory",
                json!({"action":"capture","text":"- a fact","tags":["decision","lesson"]}),
            ),
            Request::Capture(Capture {
                text: "- a fact".into(),
                tags: vec!["decision".into(), "lesson".into()],
                persona: Some("robbie".into()),
                conversation: Some("tick:1".into()),
            })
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
    fn vault_get_list_and_unset_match_the_ts_call() {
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
    }

    #[test]
    fn vault_exec_carries_every_field_and_the_turns_own_env() {
        assert_eq!(
            one_typed(
                "pbot_vault",
                json!({"action":"exec","secrets":["A","B"],"command":"echo hi","timeout_s":30})
            ),
            Request::Exec(
                VaultArgs {
                    action: "exec".into(),
                    secrets: vec!["A".into(), "B".into()],
                    command: Some("echo hi".into()),
                    timeout_s: Some(30.0),
                    name: None,
                    value: None,
                },
                Some("robbie".into()),
                ctx().env
            )
        );
    }

    #[test]
    fn task_add_carries_every_field_and_the_turns_own_env() {
        let got = one_typed(
            "pbot_task",
            json!({
                "action":"add",
                "prompt":"--check the deploy",
                "description":"42",
                "every":"10m",
                "count":3,
                "secrets":["A","B"],
                "trusted":true,
                "group":"phantomchat:group:abc",
                "replace":true
            }),
        );
        assert_eq!(
            got,
            Request::Add(
                Box::new(AddInput {
                    prompt: "--check the deploy".into(),
                    description: "42".into(),
                    every: Some("10m".into()),
                    count: Some(3.0),
                    command_secrets: vec!["A".into(), "B".into()],
                    trusted: true,
                    group: Some("phantomchat:group:abc".into()),
                    replace: true,
                    persona: Some("robbie".into()),
                    ..AddInput::default()
                }),
                ctx().env
            )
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
                vec!["task", action, "2846"]
            );
        }
    }

    #[test]
    fn notify_carries_message_voice_and_persona() {
        assert_eq!(
            one_typed(
                "pbot_notify",
                json!({"action":"send","message":"-hi","voice":"hello"})
            ),
            Request::Notify(
                NotifyArgs {
                    message: Some("-hi".into()),
                    voice: Some("hello".into()),
                },
                Some("robbie".into())
            )
        );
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
    fn an_answer_never_carries_another_commands_reason() {
        let ask = || {
            let mut runner = NativeRunner::with_backend(Recording::declining());
            run_pbot_memory(&json!({"action":"search","query":"x"}), &ctx(), &mut runner).text
        };
        crate::vault::resolve::fail("task store: file is not a database".into());
        assert!(!ask().contains("task store"));
        // Nor one recorded meanwhile by another thread.
        std::thread::spawn(|| crate::vault::resolve::fail("elsewhere".into()))
            .join()
            .unwrap();
        assert_eq!(crate::vault::resolve::take_failure(), None);
    }

    #[test]
    fn browser_device_and_group_go_in_typed() {
        assert_eq!(
            one_typed(
                "pbot_browser",
                json!({"action":"open","url":"https://x","width":800,"dy":-1.5,"user_agent":null}),
            ),
            Request::Browser(
                json!({"action":"open","url":"https://x","width":800,"dy":-1.5,"userAgent":null})
            )
        );
        assert_eq!(
            one_typed("pbot_browser", json!({"action":"read","session":"s"})),
            Request::Browser(json!({"action":"read","session":"s"}))
        );
        assert_eq!(
            one_typed(
                "pbot_device",
                json!({"action":"call","device":"Desk","tool":"bash","args":{"command":"ls"},"timeout_s":9}),
            ),
            Request::Device(DeviceArgs {
                action: "call".into(),
                device: Some("Desk".into()),
                tool: Some("bash".into()),
                args_json: r#"{"command":"ls"}"#.into(),
                timeout_s: Some(9.0),
            })
        );
        assert_eq!(
            one_typed(
                "pbot_group",
                json!({"action":"rename","title":"New","asked":true}),
            ),
            Request::Group(GroupArgs {
                action: "rename".into(),
                member: None,
                title: Some("New".into()),
                asked: true,
                message: None,
                group: None,
            })
        );
    }

    /// The live backend reads the TURN's env: an untrusted turn is refused
    /// before the host config, a relay or a browser is touched.
    #[test]
    fn an_untrusted_turn_is_refused_by_the_live_actions() {
        for (tool, args, reason) in [
            (
                "pbot_device",
                json!({"action":"list"}),
                "not a trusted turn",
            ),
            (
                "pbot_group",
                json!({"action":"post","message":"hi"}),
                "trusted",
            ),
            (
                "pbot_group",
                json!({"action":"add","member":"kai"}),
                "trusted",
            ),
            (
                "pbot_browser",
                json!({"action":"read"}),
                "require a live runtime broker session",
            ),
        ] {
            let result = run_pbot_tool(tool, &args, &ctx(), &mut NativeRunner::new());
            assert!(result.is_error, "{tool}: {}", result.text);
            assert!(result.text.contains(reason), "{tool}: {}", result.text);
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
            fn memory_search(&mut self, _: &SearchInput) -> Option<i32> {
                None
            }
            fn memory_capture(&mut self, _: &Capture) -> Option<i32> {
                None
            }
            fn task_add(&mut self, _: &AddInput, _: &BTreeMap<String, String>) -> Option<i32> {
                None
            }
            fn vault_exec(
                &mut self,
                _: &VaultArgs,
                _: Option<&str>,
                _: &BTreeMap<String, String>,
            ) -> Option<i32> {
                None
            }
            fn notify(&mut self, _: &NotifyArgs, _: Option<&str>) -> Option<i32> {
                None
            }
            fn browser(&mut self, _: &Value, _: &PbotContext) -> Option<i32> {
                None
            }
            fn device(&mut self, _: &DeviceArgs, _: &PbotContext) -> Option<i32> {
                None
            }
            fn group(&mut self, _: &GroupArgs, _: &PbotContext) -> Option<i32> {
                None
            }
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
            fn memory_search(&mut self, _: &SearchInput) -> Option<i32> {
                None
            }
            fn memory_capture(&mut self, _: &Capture) -> Option<i32> {
                None
            }
            fn task_add(&mut self, _: &AddInput, _: &BTreeMap<String, String>) -> Option<i32> {
                None
            }
            fn vault_exec(
                &mut self,
                _: &VaultArgs,
                _: Option<&str>,
                _: &BTreeMap<String, String>,
            ) -> Option<i32> {
                None
            }
            fn notify(&mut self, _: &NotifyArgs, _: Option<&str>) -> Option<i32> {
                None
            }
            fn browser(&mut self, _: &Value, _: &PbotContext) -> Option<i32> {
                None
            }
            fn device(&mut self, _: &DeviceArgs, _: &PbotContext) -> Option<i32> {
                None
            }
            fn group(&mut self, _: &GroupArgs, _: &PbotContext) -> Option<i32> {
                None
            }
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
