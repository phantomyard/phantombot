//! `phantombot device` (src/cli/device.ts, R7): run tools on the principal's
//! PC through the PhantomChat desktop app (issue #747). Protocol and trust
//! model: channels/phantomchat/local_tools.rs.
//!
//! A device shows up only while the app is running and the principal has turned
//! this persona's "Local tools" switch ON there. Called from a PhantomChat
//! group turn, the call carries that group's id. Trusted tier only. Behind
//! `PHANTOMYARD_CONTRACT_ROUTE=device` until R9.

use std::collections::BTreeMap;
use std::io::Write;
use std::sync::Arc;
use std::time::Duration;

use serde::Serialize;
use serde_json::Value;
use tokio::sync::Notify;

use crate::channels::phantomchat::control_link::{self, Identity};
use crate::channels::phantomchat::local_tools::{
    find_device, CallRequest, DeviceCapability, LocalToolsClient, ToolResult, DEFAULT_GRACE,
    MAX_CALL_MS,
};
use crate::cli::{self, ArgDef, ArgKind, CommandDef, Parent, Parsed};
use crate::config::Config;
use crate::version;

/// The device, or the app behind it, did not answer.
pub const EXIT_UNAVAILABLE: i32 = 3;

/// What `device list` and `device call` share.
pub struct DeviceInput<'a> {
    pub persona: Option<&'a str>,
    /// `None` loads the host config.
    pub config: Option<&'a Config>,
    /// Seconds to wait for devices to answer hello.
    pub wait_s: Option<f64>,
    pub json: bool,
    pub env: &'a BTreeMap<String, String>,
}

pub struct DeviceCall<'a> {
    pub device: &'a str,
    pub tool: &'a str,
    /// The tool's arguments as JSON text.
    pub args: &'a str,
    pub timeout_s: Option<f64>,
    pub group: Option<&'a str>,
    /// Extra wait after the call's own timeout.
    pub grace: Duration,
    /// Fires to cancel the call in flight.
    pub cancel: Arc<Notify>,
    /// Also cancel on SIGINT/SIGTERM (the command line, not an embedded run).
    pub on_signals: bool,
}

/// The identity to act as, or why this caller may not.
fn identity(input: &DeviceInput<'_>) -> Result<Identity, String> {
    if let Some(why) = control_link::untrusted_reason(input.env) {
        return Err(format!(
            "refused: {why}; the principal's PC is for trusted turns only"
        ));
    }
    let loaded;
    let config = match input.config {
        Some(config) => config,
        None => {
            loaded = crate::config::load(None).map_err(|e| e.to_string())?;
            &loaded
        }
    };
    let persona = control_link::persona_name(input.persona, input.env, config);
    Identity::load(config, &persona)
}

/// `describeDevice`, in its member order.
#[derive(Serialize)]
struct Described<'a> {
    device: &'a str,
    name: &'a str,
    platform: &'a str,
    tools: &'a [String],
    owner: String,
}

fn describe(d: &DeviceCapability) -> Described<'_> {
    Described {
        device: &d.device_id,
        name: &d.device_name,
        platform: &d.platform,
        tools: &d.tools,
        owner: control_link::npub(&d.owner_hex),
    }
}

pub fn run_device_list(input: &DeviceInput<'_>, out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    let wait = control_link::timer(input.wait_s.unwrap_or(5.0) * 1000.0);
    let devices = identity(input).and_then(|identity| {
        control_link::block_on(async {
            let mut client = LocalToolsClient::open(identity)?;
            let devices = client.discover(wait, None).await.map(<[_]>::to_vec);
            client.close().await;
            devices
        })?
    });
    let devices = match devices {
        Ok(devices) => devices,
        Err(e) => {
            let _ = writeln!(err, "{e}");
            return 1;
        }
    };
    if input.json {
        #[derive(Serialize)]
        struct Listing<'a> {
            devices: Vec<Described<'a>>,
        }
        let listing = Listing {
            devices: devices.iter().map(describe).collect(),
        };
        let text = serde_json::to_string_pretty(&listing).expect("strings serialize");
        let _ = writeln!(out, "{text}");
    } else if devices.is_empty() {
        let _ = writeln!(
            out,
            "no devices online (the app isn't running, or Local tools is OFF for this contact)"
        );
    } else {
        for d in &devices {
            let name = if d.device_name.is_empty() {
                "(unnamed)"
            } else {
                &d.device_name
            };
            let _ = writeln!(
                out,
                "{name}  {}  {}  tools: {}",
                d.device_id,
                d.platform,
                d.tools.join(", ")
            );
        }
    }
    0
}

/// `exitCodeFor`: the tool's own exit (0..=125) when it ran.
fn exit_code_for(r: &ToolResult) -> i32 {
    match r.status {
        "ok" => r
            .exit
            .as_ref()
            .and_then(Value::as_f64)
            .map_or(0, |n| n.trunc().clamp(0.0, 125.0) as i32),
        "cancelled" => 130,
        "timeout" => EXIT_UNAVAILABLE,
        _ => 1,
    }
}

/// Fire `cancel` on SIGINT or SIGTERM, so an interrupted call is cancelled on
/// the PC too.
fn watch_signals(cancel: &Arc<Notify>) {
    let interrupt = cancel.clone();
    tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            interrupt.notify_one();
        }
    });
    #[cfg(unix)]
    if let Ok(mut term) = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
    {
        let cancel = cancel.clone();
        tokio::spawn(async move {
            term.recv().await;
            cancel.notify_one();
        });
    }
}

pub fn run_device_call(
    input: &DeviceInput<'_>,
    call: &DeviceCall<'_>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    let mut fail = |message: &str, code: i32| {
        let _ = writeln!(err, "{message}");
        code
    };
    let Ok(args) = crate::js_json::json_parse(call.args) else {
        return fail("--args must be JSON, e.g. '{\"command\":\"ls\"}'", 1);
    };
    // `Math.round(timeoutS * 1000)`.
    let timeout_ms = call.timeout_s.map(|s| (s * 1000.0 + 0.5).floor());
    if timeout_ms.is_some_and(|ms| !(1.0..=MAX_CALL_MS).contains(&ms)) {
        let max = MAX_CALL_MS / 1000.0;
        return fail(&format!("--timeout must be 1 .. {max} seconds"), 1);
    }
    let wait = control_link::timer(input.wait_s.unwrap_or(8.0) * 1000.0);
    let group = call.group.filter(|g| !g.is_empty()).or_else(|| {
        control_link::group_id_for_conversation(
            input.env.get("PHANTOMBOT_CONVERSATION").map(String::as_str),
        )
    });
    let result = identity(input).map_err(|e| (e, 1)).and_then(|identity| {
        control_link::block_on(async {
            if call.on_signals {
                watch_signals(&call.cancel);
            }
            let mut client = LocalToolsClient::open(identity).map_err(|e| (e, 1))?;
            let result = call_device(&mut client, call, &args, wait, timeout_ms, group).await;
            client.close().await;
            result
        })
        .map_err(|e| (e, 1))?
    });
    let result = match result {
        Ok(result) => result,
        Err((message, code)) => return fail(&message, code),
    };
    if input.json {
        let text = serde_json::to_string(&result).expect("strings serialize");
        let _ = writeln!(out, "{text}");
    } else {
        if !result.output.is_empty() {
            let newline = if result.output.ends_with('\n') {
                ""
            } else {
                "\n"
            };
            let _ = write!(out, "{}{newline}", result.output);
        }
        let failed = result.exit.as_ref().and_then(Value::as_f64).unwrap_or(0.0) != 0.0;
        let truncated = result.truncated == Some(true);
        if result.status != "ok" || failed || truncated {
            let exit = result
                .exit
                .as_ref()
                .map(|e| format!(" exit={e}"))
                .unwrap_or_default();
            let cut = if truncated { " truncated" } else { "" };
            let _ = writeln!(err, "[{}{exit}{cut}]", result.status);
        }
    }
    exit_code_for(&result)
}

async fn call_device(
    client: &mut LocalToolsClient,
    call: &DeviceCall<'_>,
    args: &Value,
    wait: Duration,
    timeout_ms: Option<f64>,
    group: Option<&str>,
) -> Result<ToolResult, (String, i32)> {
    let devices = client
        .discover(wait, Some(call.device))
        .await
        .map_err(|e| (e, 1))?;
    let Some(device) = find_device(devices, call.device).cloned() else {
        let online: Vec<&str> = devices.iter().map(DeviceCapability::label).collect();
        let online = if online.is_empty() {
            "none".to_string()
        } else {
            online.join(", ")
        };
        return Err((
            format!(
                "device '{}' is not available (online: {online})",
                call.device
            ),
            EXIT_UNAVAILABLE,
        ));
    };
    client
        .call(
            &device,
            CallRequest {
                tool: call.tool,
                args,
                timeout_ms,
                group_id: group,
                grace: call.grace,
            },
            &call.cancel,
        )
        .await
        .map_err(|e| (e, 1))
}

/// `args.x === undefined ? undefined : Number(args.x)`.
fn number_arg(a: &Parsed, name: &str) -> Option<f64> {
    a.text(name).map(|text| crate::mcp::js_number(&text))
}

fn list_run(a: &Parsed) -> i32 {
    let env = std::env::vars().collect();
    let persona = a.text("persona");
    let input = DeviceInput {
        persona: persona.as_deref(),
        config: None,
        wait_s: number_arg(a, "wait"),
        json: a.truthy("json"),
        env: &env,
    };
    run_device_list(&input, &mut std::io::stdout(), &mut std::io::stderr())
}

fn call_run(a: &Parsed) -> i32 {
    let env = std::env::vars().collect();
    let text = |name: &str| a.text(name).unwrap_or_default();
    let (persona, group) = (a.text("persona"), a.text("group"));
    let input = DeviceInput {
        persona: persona.as_deref(),
        config: None,
        wait_s: number_arg(a, "wait"),
        json: a.truthy("json"),
        env: &env,
    };
    let call = DeviceCall {
        device: &text("device"),
        tool: &text("tool"),
        args: &text("args"),
        timeout_s: number_arg(a, "timeout"),
        group: group.as_deref(),
        grace: DEFAULT_GRACE,
        cancel: Arc::default(),
        on_signals: true,
    };
    run_device_call(
        &input,
        &call,
        &mut std::io::stdout(),
        &mut std::io::stderr(),
    )
}

const PERSONA_HELP: &str = "Persona (default PHANTOMBOT_PERSONA, then the default persona).";

const LIST_ARGS: &[ArgDef] = &[
    ArgDef {
        name: "persona",
        kind: ArgKind::String,
        required: false,
        description: PERSONA_HELP,
        default: None,
        alias: None,
    },
    ArgDef {
        name: "json",
        kind: ArgKind::Boolean,
        required: false,
        description: "Machine-readable output.",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "wait",
        kind: ArgKind::String,
        required: false,
        description: "Seconds to wait for answers (default 5).",
        default: None,
        alias: None,
    },
];

const LIST: CommandDef = CommandDef {
    name: "list",
    description: "List the principal's PCs that are online and lending tools.",
    args: LIST_ARGS,
    subcommands: &[],
    run: Some(list_run),
};

const CALL_ARGS: &[ArgDef] = &[
    ArgDef {
        name: "device",
        kind: ArgKind::Positional,
        required: true,
        description: "Device name or id (from `device list`).",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "tool",
        kind: ArgKind::Positional,
        required: true,
        description: "bash | read | write | edit | ls | find | grep",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "args",
        kind: ArgKind::String,
        required: true,
        description: "The tool's arguments as JSON. bash {\"command\", \"timeout\"?}; read {\"path\", \"offset\"?, \"limit\"?}; write {\"path\", \"content\"}; edit {\"path\", \"edits\": [{\"oldText\", \"newText\"}]}; ls {\"path\"?, \"limit\"?}; find {\"pattern\", \"path\"?, \"limit\"?}; grep {\"pattern\", \"path\"?, \"glob\"?, \"ignoreCase\"?, \"literal\"?, \"context\"?, \"limit\"?}.",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "timeout",
        kind: ArgKind::String,
        required: false,
        description: "Seconds the tool may run (default 120, max 600).",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "group",
        kind: ArgKind::String,
        required: false,
        description: "PhantomChat group id (default: from PHANTOMBOT_CONVERSATION).",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "wait",
        kind: ArgKind::String,
        required: false,
        description: "Seconds to wait for the device to answer (default 8).",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "persona",
        kind: ArgKind::String,
        required: false,
        description: PERSONA_HELP,
        default: None,
        alias: None,
    },
    ArgDef {
        name: "json",
        kind: ArgKind::Boolean,
        required: false,
        description: "Print the full result as JSON.",
        default: None,
        alias: None,
    },
];

const CALL: CommandDef = CommandDef {
    name: "call",
    description:
        "Run one tool on a device. Tools: bash, read, write, edit, ls, find, grep. Exit 3 = device unavailable.",
    args: CALL_ARGS,
    subcommands: &[],
    run: Some(call_run),
};

const SUBCOMMANDS: &[CommandDef] = &[LIST, CALL];

pub(crate) const DEVICE: CommandDef = CommandDef {
    name: "device",
    description:
        "Run tools on your principal's PC via the PhantomChat desktop app (needs Local tools ON for this persona there).",
    args: &[],
    subcommands: SUBCOMMANDS,
    run: None,
};

/// `device` (the command name, then its arguments). Always answered natively.
pub fn run(args: &[String]) -> Option<i32> {
    Some(cli::run_command(
        &DEVICE,
        args,
        Some(Parent {
            name: "phantombot",
            version: Some(version::VERSION),
        }),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::channels::phantomchat::control_link::fake::{env, tagged, FakeApp, Reply};
    use crate::channels::phantomchat::crypto::Rumor;
    use crate::channels::phantomchat::local_tools::{LOCAL_TOOLS_TAG, LOCAL_TOOLS_TYPE};
    use nostr::Keys;
    use serde_json::json;

    const DEVICE_ID: &str = "0123456789abcdef0123456789abcdef";

    fn reply(from: &Keys, mut body: Value, skew: i64) -> Reply {
        body["type"] = json!(LOCAL_TOOLS_TYPE);
        (
            from.clone(),
            tagged(LOCAL_TOOLS_TAG),
            body.to_string(),
            skew,
        )
    }

    fn capability() -> Value {
        json!({"t":"capability","deviceId":DEVICE_ID,"deviceName":"Desk","platform":"linux","tools":["bash","read"]})
    }

    /// The desktop app: a capability on hello, a chunked result on call.
    fn desk(owner: &Keys, rumor: &Rumor, skew: i64, answer_calls: bool) -> Vec<Reply> {
        let body: Value = serde_json::from_str(&rumor.content).unwrap();
        match body["t"].as_str() {
            Some("hello") => vec![reply(owner, capability(), skew)],
            Some("call") if answer_calls => {
                let output = format!("ran {}", body["args"]);
                let data = json!({"status":"ok","output":output,"exit":0}).to_string();
                let (a, b) = data.split_at(data.len() / 2);
                let part = |seq: u32, data: &str| {
                    let id = &body["callId"];
                    reply(
                        owner,
                        json!({"t":"result","callId":id,"seq":seq,"total":2,"data":data}),
                        skew,
                    )
                };
                // Out of order, as relays may deliver them.
                vec![part(1, b), part(0, a)]
            }
            _ => vec![],
        }
    }

    fn app(answer_calls: bool) -> FakeApp {
        FakeApp::start(true, move |owner, rumor| {
            desk(owner, rumor, 0, answer_calls)
        })
    }

    struct Run {
        code: i32,
        out: String,
        err: String,
    }

    fn list(app: &FakeApp, wait_s: f64, json: bool) -> Run {
        let (config, env) = (app.config(), env(&[]));
        let input = DeviceInput {
            persona: None,
            config: Some(&config),
            wait_s: Some(wait_s),
            json,
            env: &env,
        };
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = run_device_list(&input, &mut out, &mut err);
        Run {
            code,
            out: String::from_utf8(out).unwrap(),
            err: String::from_utf8(err).unwrap(),
        }
    }

    fn call_with(
        app: &FakeApp,
        vars: &[(&str, &str)],
        args: &str,
        timeout_s: Option<f64>,
        cancel: Arc<Notify>,
    ) -> Run {
        let (config, env) = (app.config(), env(vars));
        let input = DeviceInput {
            persona: None,
            config: Some(&config),
            wait_s: Some(3.0),
            json: false,
            env: &env,
        };
        let call = DeviceCall {
            device: "desk",
            tool: "bash",
            args,
            timeout_s,
            group: None,
            grace: Duration::from_millis(200),
            cancel,
            on_signals: false,
        };
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = run_device_call(&input, &call, &mut out, &mut err);
        Run {
            code,
            out: String::from_utf8(out).unwrap(),
            err: String::from_utf8(err).unwrap(),
        }
    }

    fn call(app: &FakeApp, args: &str, timeout_s: Option<f64>) -> Run {
        call_with(app, &[], args, timeout_s, Arc::default())
    }

    #[test]
    fn list_says_a_tagged_hello_to_the_principal_only() {
        let app = app(true);
        let run = list(&app, 1.0, true);
        assert_eq!((run.code, run.err.as_str()), (0, ""));
        let owner = control_link::npub(&app.owner.public_key().to_hex());
        assert_eq!(
            run.out,
            format!(
                "{{\n  \"devices\": [\n    {{\n      \"device\": \"{DEVICE_ID}\",\n      \"name\": \"Desk\",\n      \"platform\": \"linux\",\n      \"tools\": [\n        \"bash\",\n        \"read\"\n      ],\n      \"owner\": \"{owner}\"\n    }}\n  ]\n}}\n"
            )
        );
        let received = app.received();
        assert_eq!(received.len(), 1);
        assert_eq!(received[0].1, json!({"type":LOCAL_TOOLS_TYPE,"t":"hello"}));
        assert!(tagged(LOCAL_TOOLS_TAG)
            .iter()
            .all(|t| received[0].0.contains(t)));
        assert_eq!(app.published(), 1, "no self copy");
    }

    #[test]
    fn a_device_whose_clock_runs_a_minute_behind_is_listed() {
        let app = FakeApp::start(true, |owner, rumor| desk(owner, rumor, -60, true));
        let run = list(&app, 1.0, false);
        assert_eq!(
            run.out,
            format!("Desk  {DEVICE_ID}  linux  tools: bash, read\n")
        );
    }

    #[test]
    fn silence_a_stranger_and_an_untagged_capability_are_no_device() {
        let stranger = Keys::generate();
        let app = FakeApp::start(true, move |owner, _| {
            let mut untagged = reply(owner, capability(), 0);
            untagged.1.clear();
            vec![reply(&stranger, capability(), 0), untagged]
        });
        let run = list(&app, 0.6, false);
        assert_eq!(run.code, 0);
        assert!(run.out.starts_with("no devices online"));
    }

    #[test]
    fn a_refused_hello_fails_the_command() {
        let app = FakeApp::start(false, |_, _| vec![]);
        let run = list(&app, 1.0, false);
        assert_eq!(run.code, 1);
        assert_eq!(run.err, "no relay accepted the message\n");
    }

    #[test]
    fn call_finds_the_device_by_name_and_joins_the_chunks() {
        let app = app(true);
        let run = call(&app, r#"{"command":"ls"}"#, None);
        assert_eq!((run.code, run.err.as_str()), (0, ""));
        assert_eq!(run.out, "ran {\"command\":\"ls\"}\n");
        let body = &app.received()[1].1;
        assert_eq!(body["deviceId"], DEVICE_ID);
        assert_eq!(body["timeoutMs"], 120_000);
        assert!(body.get("groupId").is_none());
    }

    #[test]
    fn a_group_turns_call_carries_the_group_id() {
        let app = app(true);
        let vars = [
            ("PHANTOMBOT_CONVERSATION", "phantomchat:group:g123"),
            ("PHANTOMBOT_TRUSTED", "1"),
        ];
        assert_eq!(call_with(&app, &vars, "{}", None, Arc::default()).code, 0);
        assert_eq!(app.received()[1].1["groupId"], "g123");
    }

    #[test]
    fn a_silent_device_times_out_as_unavailable() {
        let app = app(false);
        let run = call(&app, "{}", Some(0.05));
        assert_eq!(run.code, EXIT_UNAVAILABLE);
        assert!(run.out.contains("no answer from device 'Desk'"));
        assert_eq!(run.err, "[timeout]\n");
    }

    #[test]
    fn another_principals_app_cannot_answer_our_call() {
        // Allowed, so only the per-call owner check stands between it and us.
        let other = Keys::generate();
        let forger = other.clone();
        let app = FakeApp::start(true, move |owner, rumor| {
            let body: Value = serde_json::from_str(&rumor.content).unwrap();
            if body["t"] != "call" {
                return desk(owner, rumor, 0, false);
            }
            let data = json!({"status":"ok","output":"forged"}).to_string();
            let id = &body["callId"];
            vec![reply(
                &forger,
                json!({"t":"result","callId":id,"seq":0,"total":1,"data":data}),
                0,
            )]
        });
        app.allow(&[app.owner.public_key(), other.public_key()]);
        let run = call(&app, "{}", Some(0.5));
        assert_eq!(run.code, EXIT_UNAVAILABLE);
        assert!(!run.out.contains("forged"));
    }

    #[test]
    fn cancelling_tells_the_app_and_exits_130() {
        let app = app(false);
        let cancel: Arc<Notify> = Arc::default();
        let run = std::thread::scope(|s| {
            s.spawn(|| {
                let deadline = std::time::Instant::now() + Duration::from_secs(10);
                while app.received().len() < 2 && std::time::Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(5));
                }
                cancel.notify_one();
            });
            call_with(&app, &[], "{}", Some(30.0), cancel.clone())
        });
        assert_eq!((run.code, run.err.as_str()), (130, "[cancelled]\n"));
        let received = app.received();
        assert_eq!(received[2].1["t"], "cancel");
        assert_eq!(received[2].1["callId"], received[1].1["callId"]);
    }

    #[test]
    fn bad_input_and_untrusted_turns_never_reach_a_relay() {
        let app = app(true);
        assert!(call(&app, "{nope", None)
            .err
            .starts_with("--args must be JSON"));
        for bad in [0.0, 600.1, f64::NAN] {
            assert_eq!(
                call(&app, "{}", Some(bad)).err,
                "--timeout must be 1 .. 600 seconds\n"
            );
        }
        let vars = [("PHANTOMBOT_TURN_ID", "t-1")];
        let run = call_with(&app, &vars, "{}", None, Arc::default());
        assert_eq!(run.code, 1);
        assert!(run.err.starts_with("refused: this is not a trusted turn"));
        assert_eq!(app.published(), 0);
    }

    #[test]
    fn the_tools_exit_code_is_clamped() {
        let code = |status, exit: Value| {
            exit_code_for(&ToolResult {
                status,
                output: String::new(),
                exit: exit.is_number().then_some(exit),
                truncated: None,
            })
        };
        assert_eq!(code("ok", json!(2)), 2);
        assert_eq!(code("ok", json!(300)), 125);
        assert_eq!(code("ok", json!(-1)), 0);
        assert_eq!(code("ok", Value::Null), 0);
        assert_eq!(code("error", json!(0)), 1);
        assert_eq!(code("timeout", Value::Null), 3);
    }

    #[test]
    fn device_has_list_and_call() {
        assert_eq!(DEVICE.name, "device");
        assert_eq!(DEVICE.subcommands.len(), 2);
        assert_eq!(CALL.args.len(), 8);
        assert!(CALL_ARGS[0].required && CALL_ARGS[1].required && CALL_ARGS[2].required);
    }
}
