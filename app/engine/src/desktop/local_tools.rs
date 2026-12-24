//! Local tools on this PC for Phantom contacts
//! (`app/host/desktop/localTools/host.ts`, phantombot #747).
//!
//! A remote phantom whose Local tools switch is ON can run bash, read, write,
//! edit, ls, find and grep here, through the engine's `tools.run`. The page
//! holds the principal's key, so it unwraps, verifies and sends; this decides.
//! The protocol is docs/LOCAL-TOOLS.md.

use std::{
    io::{self, Write},
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
};

use serde::Serialize;
use serde_json::{json, Number, Value};

use super::{
    local_access::{
        is_hex_pubkey, CallDecision, CallGroupInfo, LocalAccessState, ToolCall, LOCAL_TOOL_NAMES,
    },
    lock, read_json, write_private, EngineCall,
};
use crate::js;

pub const RESULT_CHUNK_CHARS: usize = 24_000;
pub const LOCAL_ACCESS_FILE: &str = "local-access.json";
/// Calls allowed to run at once across every contact. Each is a real process
/// that may live up to its timeout, beside the model turns.
pub const MAX_RUNNING_TOOLS: usize = 8;

/// One result as one or more messages of at most `chunk_chars` UTF-16 units. A
/// receiver joins `data` and parses it.
pub fn chunk_result(call_id: &str, result: &Value, chunk_chars: usize) -> Vec<Value> {
    let mut chunks = vec![String::new()];
    let mut used = 0;
    for c in result.to_string().chars() {
        if used + c.len_utf16() > chunk_chars {
            chunks.push(String::new());
            used = 0;
        }
        used += c.len_utf16();
        chunks.last_mut().expect("never empty").push(c);
    }
    let total = chunks.len();
    chunks
        .into_iter()
        .enumerate()
        .map(|(seq, data)| {
            json!({"t": "result", "callId": call_id, "seq": seq, "total": total, "data": data})
        })
        .collect()
}

/// `process.platform`.
fn node_platform() -> &'static str {
    match std::env::consts::OS {
        "macos" => "darwin",
        "windows" => "win32",
        other => other,
    }
}

pub struct LocalToolsOptions {
    pub data_dir: PathBuf,
    pub call: EngineCall,
    pub now: fn() -> f64,
    pub new_device_id: fn() -> String,
    pub device_name: String,
}

impl LocalToolsOptions {
    pub fn new(data_dir: PathBuf, call: EngineCall) -> Self {
        Self {
            data_dir,
            call,
            now: js::now_ms,
            new_device_id: || {
                let id: [u8; 16] = rand::random();
                id.iter().map(|byte| format!("{byte:02x}")).collect()
            },
            device_name: crate::tasks::format::hostname().unwrap_or_default(),
        }
    }
}

struct Running {
    sender: String,
    call_id: String,
    run_id: String,
    cancelled: AtomicBool,
}

struct Inner {
    access: LocalAccessState,
    running: Vec<Arc<Running>>,
    next_run: u64,
}

pub struct LocalToolsHost {
    options: LocalToolsOptions,
    inner: Mutex<Inner>,
}

/// Holds one of the [`MAX_RUNNING_TOOLS`] places; dropping it frees the place.
struct Slot<'a> {
    host: &'a LocalToolsHost,
    entry: Arc<Running>,
}

impl Drop for Slot<'_> {
    fn drop(&mut self) {
        lock(&self.host.inner)
            .running
            .retain(|entry| !Arc::ptr_eq(entry, &self.entry));
    }
}

impl LocalToolsHost {
    pub fn open(options: LocalToolsOptions) -> io::Result<Self> {
        let raw = read_json(&options.data_dir.join(LOCAL_ACCESS_FILE));
        let access =
            LocalAccessState::parse(raw.as_ref().unwrap_or(&Value::Null), options.new_device_id);
        let host = Self {
            options,
            inner: Mutex::new(Inner {
                access,
                running: Vec::new(),
                next_run: 0,
            }),
        };
        if raw.is_none() {
            host.save(&lock(&host.inner))?;
        }
        Ok(host)
    }

    fn save(&self, inner: &Inner) -> io::Result<()> {
        std::fs::create_dir_all(&self.options.data_dir)?;
        write_private(
            &self.options.data_dir.join(LOCAL_ACCESS_FILE),
            serde_json::to_string_pretty(&inner.access)?.as_bytes(),
        )
    }

    /// Who is signed in. A different identity starts with every switch OFF.
    pub fn set_owner(&self, owner_pubkey: &str) -> io::Result<()> {
        if !is_hex_pubkey(owner_pubkey) {
            return Ok(());
        }
        let mut inner = lock(&self.inner);
        if inner.access.set_owner(owner_pubkey) {
            self.cancel_where(&inner, |_| true);
        }
        self.save(&inner)
    }

    pub fn enabled(&self) -> Vec<String> {
        lock(&self.inner).access.enabled.keys().cloned().collect()
    }

    pub fn capability(&self) -> Value {
        json!({
            "t": "capability",
            "deviceId": lock(&self.inner).access.device_id,
            "deviceName": self.options.device_name,
            "platform": node_platform(),
            "tools": LOCAL_TOOL_NAMES,
        })
    }

    /// Flips one contact's switch. Neither direction asks: adding a phantom to
    /// the desktop app is the grant, and OFF in its Edit pane is the only
    /// control. OFF cancels what that contact has running. Returns the state
    /// it ended up with, and the message the contact should now be sent.
    pub fn set_local_access(&self, pubkey: &str, on: bool) -> io::Result<Value> {
        {
            let mut inner = lock(&self.inner);
            let owner = inner.access.owner_pubkey.as_deref();
            if !is_hex_pubkey(pubkey) || owner.is_none() || owner == Some(pubkey) {
                return Ok(json!({"enabled": false, "notify": null}));
            }
            if on == inner.access.is_enabled(pubkey) {
                return Ok(json!({"enabled": on, "notify": null}));
            }
            if !on {
                inner.access.enabled.remove(pubkey);
                self.save(&inner)?;
                self.cancel_where(&inner, |entry| entry.sender == pubkey);
                let revoked = json!({"t": "revoked", "deviceId": inner.access.device_id});
                return Ok(json!({"enabled": false, "notify": revoked}));
            }
            let now = Number::from((self.options.now)() as i64);
            inner.access.enabled.insert(pubkey.to_owned(), now);
            self.save(&inner)?;
        }
        Ok(json!({"enabled": true, "notify": self.capability()}))
    }

    /// One verified rumor from `sender`. What comes back is what to send them:
    /// usually nothing.
    pub async fn handle_message(
        &self,
        sender: &str,
        payload: &Value,
        group: Option<&CallGroupInfo>,
    ) -> io::Result<Vec<Value>> {
        if !is_hex_pubkey(sender) {
            return Ok(Vec::new());
        }
        match payload["t"].as_str() {
            Some("hello") if lock(&self.inner).access.is_enabled(sender) => {
                Ok(vec![self.capability()])
            }
            Some("cancel") => {
                // A contact may only cancel its own call.
                if let Some(call_id) = payload["callId"].as_str() {
                    self.cancel_where(&lock(&self.inner), |entry| {
                        entry.sender == sender && entry.call_id == call_id
                    });
                }
                Ok(Vec::new())
            }
            Some("call") => {
                let Some(call) = ToolCall::parse(payload) else {
                    return Ok(Vec::new());
                };
                let result = match self.admit(sender, &call, group)? {
                    None => return Ok(Vec::new()),
                    Some(Err(busy)) => busy,
                    Some(Ok(slot)) => self.run(slot, &call).await,
                };
                Ok(chunk_result(&call.call_id, &result, RESULT_CHUNK_CHARS))
            }
            _ => Ok(Vec::new()),
        }
    }

    /// The gate, the running cap and the replay memory, as one step. `None`
    /// gets no answer. A call refused as busy is not remembered, so the same
    /// call can be sent again.
    fn admit(
        &self,
        sender: &str,
        call: &ToolCall,
        group: Option<&CallGroupInfo>,
    ) -> io::Result<Option<Result<Slot<'_>, Value>>> {
        let now = (self.options.now)();
        let mut inner = lock(&self.inner);
        if inner.access.decide(sender, call, group, now) != CallDecision::Run {
            return Ok(None);
        }
        if inner.running.len() >= MAX_RUNNING_TOOLS {
            return Ok(Some(Err(json!({
                "status": "error",
                "output": format!("busy: {MAX_RUNNING_TOOLS} tool calls already running on this PC"),
            }))));
        }
        inner.access.remember(sender, call, now);
        self.save(&inner)?;
        inner.next_run += 1;
        // The sender picks callId; the engine sees an id of ours, unique per run.
        let entry = Arc::new(Running {
            sender: sender.to_owned(),
            call_id: call.call_id.clone(),
            run_id: format!("lt-{}-{now}", inner.next_run),
            cancelled: AtomicBool::new(false),
        });
        inner.running.push(entry.clone());
        Ok(Some(Ok(Slot { host: self, entry })))
    }

    pub fn running_count(&self) -> usize {
        lock(&self.inner).running.len()
    }

    async fn run(&self, slot: Slot<'_>, call: &ToolCall) -> Value {
        let mut params = json!({
            "callId": slot.entry.run_id, "tool": call.tool, "args": call.args,
        });
        let timeout = call.timeout_ms.as_ref();
        if let Some(timeout) = timeout.filter(|timeout| timeout.as_f64() != Some(0.0)) {
            params["timeoutMs"] = timeout.clone().into();
        }
        let mut result = (self.options.call)("tools.run", params)
            .await
            .unwrap_or_else(|error| json!({"status": "error", "output": error.message}));
        let entry = slot.entry.clone();
        drop(slot);
        if entry.cancelled.load(Ordering::SeqCst) {
            if !result.is_object() {
                result = json!({});
            }
            result["status"] = "cancelled".into();
        }
        if let Err(error) = self.log(&entry.sender, call, &result) {
            crate::log::error(
                "could not write the local tool log",
                &[("error", json!(error.to_string()))],
            );
        }
        result
    }

    fn cancel_where(&self, inner: &Inner, matches: impl Fn(&Running) -> bool) {
        for entry in inner.running.iter().filter(|entry| matches(entry)) {
            entry.cancelled.store(true, Ordering::SeqCst);
            tokio::spawn((self.options.call)(
                "tools.cancel",
                json!({"callId": entry.run_id}),
            ));
        }
    }

    /// Metadata only. Commands and file contents stay out of the log.
    fn log(&self, sender: &str, call: &ToolCall, result: &Value) -> io::Result<()> {
        #[derive(Serialize)]
        struct Line<'a> {
            at: String,
            contact: &'a str,
            tool: &'a str,
            #[serde(skip_serializing_if = "Option::is_none")]
            status: Option<&'a Value>,
            #[serde(skip_serializing_if = "Option::is_none")]
            exit: Option<&'a Value>,
        }
        let mut line = serde_json::to_string(&Line {
            at: js::iso((self.options.now)()),
            contact: sender,
            tool: &call.tool,
            status: result.get("status"),
            exit: result.get("exit"),
        })?;
        line.push('\n');
        std::fs::create_dir_all(&self.options.data_dir)?;
        let mut options = std::fs::OpenOptions::new();
        options.append(true).create(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        options
            .open(self.options.data_dir.join("local-tools.log"))?
            .write_all(line.as_bytes())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::desktop::CallResult;
    use futures_util::{future::join_all, FutureExt};
    use std::{collections::HashMap, path::Path};
    use tokio::sync::oneshot;

    const NOW: f64 = 1_800_000_000_000.0;

    fn key(c: char) -> String {
        c.to_string().repeat(64)
    }

    fn device() -> String {
        "0".repeat(32)
    }

    /// Answers `tools.run` at once, or when cancelled for `{hang: true}`.
    #[derive(Default)]
    struct Tools {
        runs: Mutex<Vec<Value>>,
        cancels: Mutex<Vec<String>>,
        pending: Mutex<HashMap<String, oneshot::Sender<()>>>,
    }

    impl Tools {
        fn answer(
            &self,
            method: &str,
            params: Value,
        ) -> futures_util::future::BoxFuture<'static, CallResult> {
            let id = params["callId"].as_str().unwrap().to_owned();
            if method == "tools.cancel" {
                drop(self.pending.lock().unwrap().remove(&id));
                self.cancels.lock().unwrap().push(id);
                return std::future::ready(Ok(Value::Null)).boxed();
            }
            assert_eq!(method, "tools.run");
            self.runs.lock().unwrap().push(params.clone());
            if params["args"]["hang"] == true {
                let (send, wait) = oneshot::channel::<()>();
                self.pending.lock().unwrap().insert(id, send);
                return async move {
                    let _ = wait.await;
                    Ok(json!({"status": "error", "output": "aborted"}))
                }
                .boxed();
            }
            let output = format!("{}:{}", params["tool"].as_str().unwrap(), params["args"]);
            std::future::ready(Ok(json!({"status": "ok", "output": output, "exit": 0}))).boxed()
        }
    }

    fn open(dir: &Path, tools: &Arc<Tools>) -> LocalToolsHost {
        let tools = tools.clone();
        let host = LocalToolsHost::open(LocalToolsOptions {
            data_dir: dir.to_owned(),
            call: Arc::new(move |method, params| tools.answer(method, params)),
            now: || NOW,
            new_device_id: device,
            device_name: "pc".into(),
        })
        .unwrap();
        host.set_owner(&key('a')).unwrap();
        host
    }

    fn setup() -> (tempfile::TempDir, Arc<Tools>, Arc<LocalToolsHost>) {
        let dir = tempfile::tempdir().unwrap();
        let tools = Arc::new(Tools::default());
        let host = Arc::new(open(dir.path(), &tools));
        (dir, tools, host)
    }

    fn call(id: &str, args: Value) -> Value {
        json!({
            "t": "call", "callId": id, "deviceId": device(), "tool": "bash",
            "args": args, "expiresAt": NOW + 60_000.0,
        })
    }

    async fn send(host: &LocalToolsHost, sender: char, payload: Value) -> Vec<Value> {
        host.handle_message(&key(sender), &payload, None)
            .await
            .unwrap()
    }

    /// Starts a call that hangs and waits until it holds a place.
    async fn hang(
        host: &Arc<LocalToolsHost>,
        sender: char,
        id: &str,
    ) -> tokio::task::JoinHandle<Vec<Value>> {
        let before = host.running_count();
        let (host_task, payload) = (host.clone(), call(id, json!({"hang": true})));
        let task = tokio::spawn(async move { send(&host_task, sender, payload).await });
        while host.running_count() == before {
            tokio::task::yield_now().await;
        }
        task
    }

    fn data(message: &Value) -> Value {
        serde_json::from_str(message["data"].as_str().unwrap()).unwrap()
    }

    #[tokio::test]
    async fn answers_nothing_while_the_switch_is_off() {
        let (_dir, tools, host) = setup();
        assert!(send(&host, 'b', json!({"t": "hello"})).await.is_empty());
        assert!(send(&host, 'b', call("c1", json!({}))).await.is_empty());
        assert!(tools.runs.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn turns_on_with_no_dialog_then_advertises_and_runs_calls_once() {
        let (_dir, tools, host) = setup();
        let on = host.set_local_access(&key('b'), true).unwrap();
        assert_eq!(on["enabled"], true);
        assert_eq!(
            on["notify"],
            json!({
                "t": "capability", "deviceId": device(), "deviceName": "pc",
                "platform": node_platform(),
                "tools": ["bash", "read", "write", "edit", "ls", "find", "grep"],
            })
        );
        assert_eq!(
            send(&host, 'b', json!({"t": "hello"})).await,
            [host.capability()]
        );
        let ls = call("c1", json!({"command": "ls"}));
        let expected = json!({"status": "ok", "output": "bash:{\"command\":\"ls\"}", "exit": 0});
        assert_eq!(
            send(&host, 'b', ls.clone()).await,
            chunk_result("c1", &expected, RESULT_CHUNK_CHARS)
        );
        assert!(send(&host, 'b', ls).await.is_empty());
        assert_eq!(tools.runs.lock().unwrap().len(), 1);
        // Another contact gets nothing, and the owner can never be switched on.
        assert!(send(&host, 'c', call("c2", json!({}))).await.is_empty());
        let off = json!({"enabled": false, "notify": null});
        assert_eq!(host.set_local_access(&key('a'), true).unwrap(), off);
        // Already on: no second capability is sent.
        assert_eq!(
            host.set_local_access(&key('b'), true).unwrap(),
            json!({"enabled": true, "notify": null})
        );
    }

    #[tokio::test]
    async fn passes_a_timeout_on_and_leaves_zero_to_the_engine() {
        let (_dir, tools, host) = setup();
        host.set_local_access(&key('b'), true).unwrap();
        for (id, timeout) in [("t1", 5000), ("t2", 0)] {
            let mut call = call(id, json!({}));
            call["timeoutMs"] = timeout.into();
            send(&host, 'b', call).await;
        }
        let runs = tools.runs.lock().unwrap();
        assert_eq!(runs[0]["timeoutMs"], 5000);
        assert_eq!(runs[0]["callId"], "lt-1-1800000000000");
        assert!(runs[1].get("timeoutMs").is_none());
    }

    #[tokio::test]
    async fn the_grant_and_an_off_survive_a_host_restart() {
        let (dir, tools, host) = setup();
        host.set_local_access(&key('b'), true).unwrap();
        let restarted = open(dir.path(), &tools);
        assert_eq!(restarted.enabled(), [key('b')]);
        restarted.set_local_access(&key('b'), false).unwrap();
        assert!(open(dir.path(), &tools).enabled().is_empty());
    }

    #[tokio::test]
    async fn opens_the_file_the_typescript_host_wrote() {
        let (dir, tools) = (tempfile::tempdir().unwrap(), Arc::new(Tools::default()));
        let file = dir.path().join(LOCAL_ACCESS_FILE);
        let (owner, contact) = (key('a'), key('b'));
        let written = format!(
            r#"{{
  "deviceId": "5f63df8c1b257080ce712504b8e2b1e1",
  "ownerPubkey": "{owner}",
  "enabled": {{
    "{contact}": 1798072994631
  }},
  "seenCalls": {{}}
}}"#
        );
        std::fs::write(&file, &written).unwrap();
        let host = open(dir.path(), &tools);
        assert_eq!(host.enabled(), [contact]);
        assert_eq!(
            host.capability()["deviceId"],
            "5f63df8c1b257080ce712504b8e2b1e1"
        );
        // Signing in saved it again, with the same layout.
        assert_eq!(std::fs::read_to_string(&file).unwrap(), written);
    }

    #[tokio::test]
    async fn off_cancels_what_that_contact_has_running_and_says_revoked() {
        let (_dir, tools, host) = setup();
        host.set_local_access(&key('b'), true).unwrap();
        let running = hang(&host, 'b', "c1").await;
        assert_eq!(
            host.set_local_access(&key('b'), false).unwrap()["notify"],
            json!({"t": "revoked", "deviceId": device()})
        );
        assert_eq!(data(&running.await.unwrap()[0])["status"], "cancelled");
        assert_eq!(tools.cancels.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn a_contact_cancels_only_its_own_call() {
        let (_dir, tools, host) = setup();
        host.set_local_access(&key('b'), true).unwrap();
        host.set_local_access(&key('c'), true).unwrap();
        let mine = hang(&host, 'b', "same").await;
        let cancel = json!({"t": "cancel", "callId": "same"});
        send(&host, 'c', cancel.clone()).await;
        tokio::task::yield_now().await;
        assert!(tools.cancels.lock().unwrap().is_empty());
        assert_eq!(host.running_count(), 1);
        send(&host, 'b', cancel).await;
        assert_eq!(data(&mine.await.unwrap()[0])["status"], "cancelled");
    }

    #[tokio::test]
    async fn refuses_a_call_past_the_cap_and_a_finished_call_frees_its_slot() {
        let (_dir, tools, host) = setup();
        host.set_local_access(&key('b'), true).unwrap();
        let mut running = Vec::new();
        for i in 0..MAX_RUNNING_TOOLS {
            running.push(hang(&host, 'b', &format!("h{i}")).await);
        }
        let over = call("over", json!({"command": "ls"}));
        let refused = data(&send(&host, 'b', over.clone()).await[0]);
        assert_eq!(refused["status"], "error");
        assert!(refused["output"].as_str().unwrap().contains("busy"));
        assert_eq!(tools.runs.lock().unwrap().len(), MAX_RUNNING_TOOLS);
        send(&host, 'b', json!({"t": "cancel", "callId": "h0"})).await;
        running.remove(0).await.unwrap();
        assert_eq!(host.running_count(), MAX_RUNNING_TOOLS - 1);
        // Not remembered when refused, so the same call runs once a slot is free.
        assert_eq!(data(&send(&host, 'b', over).await[0])["status"], "ok");
        host.set_local_access(&key('b'), false).unwrap();
        join_all(running).await;
        assert_eq!(host.running_count(), 0);
    }

    #[tokio::test]
    async fn a_new_identity_starts_with_every_switch_off_and_cancels_what_runs() {
        let (_dir, tools, host) = setup();
        host.set_local_access(&key('b'), true).unwrap();
        let running = hang(&host, 'b', "c1").await;
        host.set_owner(&key('c')).unwrap();
        assert!(host.enabled().is_empty());
        assert_eq!(data(&running.await.unwrap()[0])["status"], "cancelled");
        assert_eq!(tools.cancels.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn the_log_has_no_command() {
        let (dir, _tools, host) = setup();
        host.set_local_access(&key('b'), true).unwrap();
        send(&host, 'b', call("c1", json!({"command": "cat secret.txt"}))).await;
        let log = std::fs::read_to_string(dir.path().join("local-tools.log")).unwrap();
        let contact = key('b');
        assert_eq!(
            log,
            format!("{{\"at\":\"2027-01-15T08:00:00.000Z\",\"contact\":\"{contact}\",\"tool\":\"bash\",\"status\":\"ok\",\"exit\":0}}\n")
        );
    }

    #[test]
    fn splits_a_large_result_and_the_parts_join_back() {
        let result = json!({"status": "ok", "output": "x😀é".repeat(20)});
        let parts = chunk_result("c", &result, 20);
        assert!(parts.len() > 1);
        let mut joined = String::new();
        for (seq, part) in parts.iter().enumerate() {
            let data = part["data"].as_str().unwrap();
            assert!(data.encode_utf16().count() <= 20);
            assert_eq!(
                (&part["seq"], &part["total"]),
                (&json!(seq), &json!(parts.len()))
            );
            joined.push_str(data);
        }
        assert_eq!(serde_json::from_str::<Value>(&joined).unwrap(), result);
    }
}
