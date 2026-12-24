//! The dispatcher in front of a real engine with a scripted harness.

use std::{sync::Mutex, time::Duration};

use tokio::task::JoinHandle;

use super::{
    super::dispatch::*,
    turns::{fake, home, wait_for, Fake},
    *,
};
use crate::{desktop::CallResult, turn::harness::AbortSignal};

struct Desk {
    dir: tempfile::TempDir,
    host: Arc<Dispatcher>,
    events: Arc<Mutex<Vec<HostEvent>>>,
}

fn desk_with(bot: &Arc<Fake>, run_tool: Option<ToolRunner>) -> Desk {
    let Home { dir, engine } = home(&["ana"], &[bot]);
    let events: Arc<Mutex<Vec<HostEvent>>> = Arc::default();
    let seen = events.clone();
    let emit: Emit = Arc::new(move |event| lock(&seen).push(event));
    let host = Dispatcher::new(engine, json!({"phantombot": "1.2.3"}), emit, run_tool);
    Desk { dir, host, events }
}

fn desk() -> Desk {
    desk_with(&Arc::new(fake("native")), None)
}

fn hanging() -> Arc<Fake> {
    Arc::new(Fake {
        hang: true,
        ..fake("native")
    })
}

impl Desk {
    async fn call(&self, method: &str, params: Value) -> CallResult {
        self.host.call(method, params).await
    }
    async fn ok(&self, method: &str, params: Value) -> Value {
        self.call(method, params).await.unwrap()
    }
    /// The error's code and message.
    async fn no(&self, method: &str, params: Value) -> (String, String) {
        let e = self.call(method, params).await.unwrap_err();
        (e.code, e.message)
    }
    fn start(&self, method: &'static str, params: Value) -> JoinHandle<CallResult> {
        let host = self.host.clone();
        tokio::spawn(async move { host.call(method, params).await })
    }
}

fn turn(id: &str) -> Value {
    json!({"persona": "ana", "turnId": id, "options": {"message": "ping"}})
}

/// Runs until it is aborted, unless `args.now` is set.
fn patient() -> ToolRunner {
    Arc::new(
        |tool: &str, args: &Map<String, Value>, signal: &AbortSignal| {
            if args.contains_key("fail") {
                return Err("boom".into());
            }
            while !args.contains_key("now") && !signal.is_aborted() {
                std::thread::sleep(Duration::from_millis(5));
            }
            Ok(ToolRun {
                output: format!("ran {tool}"),
                exit: Some(0),
                truncated: args.contains_key("long"),
                ..ToolRun::default()
            })
        },
    )
}

fn tool(id: &str, args: Value) -> Value {
    json!({"callId": id, "tool": "bash", "args": args})
}

/// The shell's list, less the channel methods of the next slice.
#[tokio::test]
async fn every_method_the_shell_forwards_is_known() {
    let shell = include_str!("../../../../src-tauri/src/methods.rs");
    let list = shell.split("PHANTOMBOT_METHODS: &[&str] = &[").nth(1);
    let list = list.unwrap().split(']').next().unwrap();
    let methods: Vec<&str> = list.split('"').skip(1).step_by(2).collect();
    assert_eq!(methods.len(), 37);
    let desk = desk();
    // A closed engine refuses before any method reaches the network.
    desk.host.close().await;
    for method in methods {
        if let Err(e) = desk.call(method, json!({})).await {
            assert!(!e.message.contains("unknown method"), "{method}");
            assert_eq!(e.code == "not_supported", {
                method.starts_with("persona.phantomchat.") || method == "tools.run"
            });
        }
    }
    let (code, message) = desk.no("persona.secrets.get", json!({})).await;
    assert_eq!(code, "invalid_argument");
    assert_eq!(message, "unknown method persona.secrets.get");
}

#[tokio::test]
async fn a_turn_is_the_principals_and_streams_before_its_result() {
    let bot = Arc::new(fake("native"));
    bot.say(&["pong"]);
    let desk = desk_with(&bot, None);
    let result = desk.ok("persona.turn", turn("t1")).await;
    assert_eq!(result["text"], "pong");
    assert_eq!(result["held"], false);
    let events = lock(&desk.events).clone();
    let data = |event: &HostEvent| {
        let HostEvent::Turn { turn_id, data } = event;
        assert_eq!(turn_id, "t1");
        data.clone()
    };
    let events: Vec<Value> = events.iter().map(data).collect();
    let done = json!({"type": "done", "text": "pong", "held": false});
    assert_eq!(events, [json!({"type": "text", "text": "pong"}), done]);
    // The owner's words are not screened.
    assert_eq!(bot.turn(0).user_message, "ping");
    // The id is free again.
    desk.ok("persona.turn", turn("t1")).await;
}

#[tokio::test]
async fn bad_requests_never_reach_the_model() {
    let bot = Arc::new(fake("native"));
    let desk = desk_with(&bot, None);
    let with = |options: Value| json!({"persona": "ana", "turnId": "t", "options": options});
    for params in [
        with(json!({"message": "x", "source": "admin"})),
        with(json!({"message": "x", "source": 1})),
        with(json!({"message": "x", "tools": "root"})),
        with(json!({"message": ""})),
        with(json!(null)),
        json!({"persona": "ana", "turnId": "a b", "options": {"message": "x"}}),
        json!({"persona": "../etc", "turnId": "t", "options": {"message": "x"}}),
        json!({"persona": "-ana", "turnId": "t", "options": {"message": "x"}}),
        json!(["ana"]),
    ] {
        let (code, _) = desk.no("persona.turn", params.clone()).await;
        assert_eq!(code, "invalid_argument", "{params}");
    }
    let (code, _) = desk
        .no("persona.askJson", json!({"persona": "ana", "options": []}))
        .await;
    assert_eq!(code, "invalid_argument");
    assert_eq!(bot.ran(), 0);
}

#[tokio::test]
async fn a_running_turn_is_cancelled_by_its_id() {
    let bot = hanging();
    let desk = desk_with(&bot, None);
    let running = desk.start("persona.turn", turn("t1"));
    while bot.ran() == 0 {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let (code, message) = desk.no("persona.turn", turn("t1")).await;
    assert_eq!(code, "invalid_argument");
    assert_eq!(message, "turn t1 is already running");
    let cancel = |id: &str| desk.ok("turn.cancel", json!({"turnId": id}));
    assert_eq!(cancel("other").await, false);
    assert_eq!(cancel("t1").await, true);
    assert_eq!(running.await.unwrap().unwrap_err().code, "cancelled");
    assert_eq!(cancel("t1").await, false);
}

#[tokio::test]
async fn model_calls_share_one_cap_and_give_their_place_back() {
    let bot = hanging();
    let desk = desk_with(&bot, None);
    let ask = json!({"persona": "ana", "options": {"message": "x"}});
    let mut running = vec![desk.start("persona.askJson", ask.clone())];
    for i in 1..MAX_RUNNING_TURNS {
        running.push(desk.start("persona.turn", turn(&format!("t{i}"))));
    }
    while bot.ran() < MAX_RUNNING_TURNS {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let decide = json!({"persona": "ana", "options": {}});
    for (method, params) in [
        ("persona.turn", turn("over")),
        ("persona.askJson", ask),
        ("persona.decide", decide.clone()),
    ] {
        let (code, message) = desk.no(method, params).await;
        assert_eq!(code, "busy", "{method}");
        let expected = "4 model calls already running; wait or cancel one";
        assert_eq!(message, expected);
    }
    // Shutdown ends all of them, the askJson too.
    desk.host.close().await;
    for call in running {
        assert_eq!(call.await.unwrap().unwrap_err().code, "cancelled");
    }
    // A leaked place per failure would answer busy here.
    for _ in 0..=MAX_RUNNING_TURNS {
        let (code, _) = desk.no("persona.decide", decide.clone()).await;
        assert_eq!(code, "engine_closed");
    }
}

#[tokio::test]
async fn the_engine_answers_through_its_methods() {
    let desk = desk();
    assert_eq!(desk.ok("info", Value::Null).await["phantombot"], "1.2.3");
    assert_eq!(desk.ok("platformModels.supported", json!({})).await, true);
    let bo = json!({"persona": "bo"});
    let create = json!({"persona": "bo", "options": {"identity": "Bo"}});
    assert_eq!(desk.ok("personas.create", create).await, Value::Null);
    assert_eq!(
        desk.ok("personas.list", json!({})).await,
        json!(["ana", "bo"])
    );
    assert_eq!(desk.ok("personas.exists", bo.clone()).await, true);

    let set = json!({"persona": "bo", "name": "K", "value": "v"});
    let key = json!({"persona": "bo", "name": "K"});
    assert_eq!(desk.ok("persona.secrets.set", set).await, Value::Null);
    assert_eq!(desk.ok("persona.secrets.has", key.clone()).await, true);
    desk.ok("persona.secrets.delete", key.clone()).await;
    assert_eq!(desk.ok("persona.secrets.has", key).await, false);

    let config = json!({"brain": {"chain": ["claude"]}});
    let configure = json!({"persona": "bo", "config": config});
    assert_eq!(desk.ok("persona.configure", configure).await, Value::Null);
    assert_eq!(desk.ok("persona.brain", bo.clone()).await["hasKey"], false);

    let note = json!({"persona": "bo", "text": "the gate code is on the fridge",
        "options": {"tags": ["decision"]}});
    assert_eq!(desk.ok("persona.memory.capture", note).await, Value::Null);
    let search = json!({"persona": "bo", "query": "fridge", "options": {"limit": 3}});
    let hits = desk.ok("persona.memory.search", search).await;
    assert!(hits[0]["snippet"].as_str().unwrap().contains("fridge"));
    assert_eq!(
        desk.ok("persona.memory.refresh", bo.clone()).await["removed"],
        0
    );

    assert_eq!(desk.ok("personas.delete", bo.clone()).await, true);
    assert_eq!(desk.ok("personas.delete", bo.clone()).await, false);
    let (code, _) = desk.no("persona.brain", bo).await;
    assert_eq!(code, "persona_not_found");
    assert!(desk.dir.path().join("data").exists());
}

#[tokio::test]
async fn provider_lists_and_checks_look_at_their_input_first() {
    let desk = desk();
    let voices = desk.ok("voiceModels.providers", json!({})).await;
    assert_eq!(voices.as_array().unwrap().len(), 6);
    for method in ["providers.list", "embeddings.providers"] {
        assert!(desk.ok(method, json!({})).await[0]["id"].is_string());
    }
    // No key: answered without asking anyone.
    let none = desk
        .ok("platformModels.check", json!({"apiKey": " "}))
        .await;
    assert_eq!(none, json!({"status": "unavailable", "detail": "no token"}));
    let none = json!({"provider": "typesafe", "apiKey": null});
    let none = desk.ok("decisionModels.check", none).await;
    assert_eq!(none["status"], "unverified");
    let long = "k".repeat(4097);
    for (method, params) in [
        ("platformModels.check", json!({"apiKey": 7})),
        ("platformModels.check", json!({"apiKey": long})),
        ("providers.check", json!({"apiKey": "k"})),
        (
            "providers.check",
            json!({"provider": "openrouter", "apiKey": 7}),
        ),
        (
            "providers.check",
            json!({"provider": "openrouter", "baseUrl": 7}),
        ),
        (
            "decisionModels.check",
            json!({"provider": "typesafe", "apiKey": 7}),
        ),
        (
            "embeddings.check",
            json!({"provider": "gemini", "apiKey": 7}),
        ),
        ("voiceModels.check", json!({"modality": "both"})),
        ("persona.configure", json!({"persona": "ana"})),
        (
            "persona.secrets.set",
            json!({"persona": "ana", "name": "K"}),
        ),
    ] {
        let (code, _) = desk.no(method, params.clone()).await;
        assert_eq!(code, "invalid_argument", "{method} {params}");
    }
}

#[tokio::test]
async fn a_local_tool_runs_and_reports() {
    let desk = desk_with(&Arc::new(fake("native")), Some(patient()));
    let run = |args: Value| desk.ok("tools.run", tool("c1", args));
    assert_eq!(
        run(json!({"now": 1})).await,
        json!({"status": "ok", "output": "ran bash", "exit": 0})
    );
    assert_eq!(run(json!({"now": 1, "long": 1})).await["truncated"], true);
    assert_eq!(
        run(json!({"fail": 1})).await,
        json!({"status": "error", "output": "boom"})
    );
    for params in [
        json!({"callId": "c", "tool": "rm"}),
        json!({"callId": "c d", "tool": "ls"}),
        json!({"callId": "c", "tool": "ls", "args": []}),
        json!({"callId": "c", "tool": "ls", "timeoutMs": 0}),
        json!({"callId": "c", "tool": "ls", "timeoutMs": "1"}),
    ] {
        let (code, _) = desk.no("tools.run", params.clone()).await;
        assert_eq!(code, "invalid_argument", "{params}");
    }
}

#[tokio::test]
async fn a_local_tool_stops_on_its_limit_or_a_cancel() {
    let desk = desk_with(&Arc::new(fake("native")), Some(patient()));
    let mut limited = tool("c1", json!({}));
    limited["timeoutMs"] = json!(30);
    let ended = desk.ok("tools.run", limited).await;
    assert_eq!(ended["status"], "timeout");
    assert_eq!(ended["output"], "ran bash");

    let running = desk.start("tools.run", tool("c2", json!({})));
    let cancel = json!({"callId": "c2"});
    tokio::task::yield_now().await;
    let (_, message) = desk.no("tools.run", tool("c2", json!({}))).await;
    assert_eq!(message, "tool call c2 is already running");
    assert_eq!(desk.ok("tools.cancel", cancel).await, true);
    assert_eq!(running.await.unwrap().unwrap()["status"], "cancelled");
}

#[tokio::test]
async fn a_cancel_that_overtakes_its_tool_still_counts_once() {
    let desk = desk_with(&Arc::new(fake("native")), Some(patient()));
    let cancel = json!({"callId": "c1"});
    assert_eq!(desk.ok("tools.cancel", cancel.clone()).await, false);
    assert_eq!(desk.ok("tools.cancel", cancel).await, false);
    // It would run for two minutes.
    let ended = desk.ok("tools.run", tool("c1", json!({}))).await;
    assert_eq!(ended["status"], "cancelled");
    let ended = desk.ok("tools.run", tool("c1", json!({"now": 1}))).await;
    assert_eq!(ended["status"], "ok");
}

#[tokio::test]
async fn local_tools_have_a_cap_and_end_with_the_host() {
    let desk = desk_with(&Arc::new(fake("native")), Some(patient()));
    let started = |i: usize| desk.start("tools.run", tool(&format!("c{i}"), json!({})));
    let running: Vec<_> = (0..MAX_RUNNING_TOOLS).map(started).collect();
    loop {
        let one_more = desk
            .call("tools.run", tool("over", json!({"now": 1})))
            .await;
        if let Err(e) = one_more {
            assert_eq!(e.code, "busy");
            assert_eq!(
                e.message,
                "8 tool calls already running; wait or cancel one"
            );
            break;
        }
    }
    desk.host.close().await;
    for call in running {
        assert!(call.is_finished() || call.await.unwrap().unwrap()["status"] == "cancelled");
    }
    let (code, _) = desk.no("tools.run", tool("late", json!({}))).await;
    assert_eq!(code, "engine_closed");
}

#[test]
fn a_call_nobody_waits_for_still_holds_its_place() {
    let bot = hanging();
    let desk = desk_with(&bot, None);
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let running = desk.start("persona.turn", turn("t1"));
        while bot.ran() == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        running.abort();
        let _ = running.await;
        let (_, message) = desk.no("persona.turn", turn("t1")).await;
        assert_eq!(message, "turn t1 is already running");
        assert_eq!(desk.ok("turn.cancel", json!({"turnId": "t1"})).await, true);
        desk.host.close().await;
    });
    wait_for(|| bot.ran() == 1);
}
