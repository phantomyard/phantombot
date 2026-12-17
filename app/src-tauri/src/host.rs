//! Shell side of the phantombot bridge, ported from the Electron app's
//! `electron/phantombot/client.ts`: starts the sidecar on first use, speaks
//! its JSON-lines protocol and checks every page request before it gets
//! there. No Tauri types, so the tests drive it with a fake host.
//!
//! The host is per app: its root is `<app data>/phantombot`, so the app's
//! personas, encrypted vaults and memory never touch a phantombot installed
//! on the same machine, and the engine's root lock refuses a second writer.

use serde_json::{json, Value};
use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
    process::Stdio,
    sync::{Arc, Mutex as StdMutex},
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    process::{Child, ChildStdin, Command},
    sync::{oneshot, Mutex},
};

use crate::methods::{is_desktop_method, is_phantombot_method, MAX_REQUEST_BYTES};

/// What the page gets back: `{ok: true, value}` or `{ok: false, error: {code, message}}`.
pub fn ok(value: Value) -> Value {
    json!({"ok": true, "value": value})
}

pub fn failure(code: &str, message: &str) -> Value {
    json!({"ok": false, "error": {"code": code, "message": message}})
}

/// Shape checks before a request leaves the shell: allowlisted method, plain
/// JSON object, size cap. Returns the params object to send.
pub fn check_request(method: &str, params: Option<Value>, desktop: bool) -> Result<Value, Value> {
    let known = if desktop {
        is_desktop_method(method)
    } else {
        is_phantombot_method(method)
    };
    if !known {
        return Err(failure("invalid_argument", "unknown method"));
    }
    let params = params.unwrap_or_else(|| json!({}));
    if !params.is_object() {
        return Err(failure("invalid_argument", "params must be an object"));
    }
    let size = serde_json::to_vec(&params)
        .map(|v| v.len())
        .unwrap_or(usize::MAX);
    if size > MAX_REQUEST_BYTES {
        return Err(failure("invalid_argument", "request too large"));
    }
    Ok(params)
}

/// Something the host pushed without being asked.
#[derive(Debug, Clone, PartialEq)]
pub enum HostEvent {
    /// One event of a running `persona.turn`.
    Turn { turn_id: String, data: Value },
    /// A hosted PhantomChat channel changed state.
    Channel { persona: String, data: Value },
}

pub struct HostOptions {
    pub binary: PathBuf,
    /// Engine root: `<app data>/phantombot`.
    pub root: PathBuf,
    /// App data dir: the desktop settings files.
    pub data: PathBuf,
    /// The OS-keystore app key, sent once on stdin. None = no keystore.
    pub app_key: Option<String>,
    pub on_event: Box<dyn Fn(HostEvent) + Send + Sync>,
    /// One stderr line from the host (the engine's redacted JSON log).
    pub on_log: Box<dyn Fn(String) + Send + Sync>,
}

type Reply = Result<Value, (String, String)>;

struct Running {
    stdin: Arc<Mutex<ChildStdin>>,
    child: Arc<Mutex<Child>>,
    generation: u64,
}

#[derive(Default)]
struct Shared {
    running: Option<Running>,
    next_id: u64,
    generation: u64,
    pending: HashMap<u64, (u64, oneshot::Sender<Reply>)>,
    turns: HashSet<String>,
}

#[derive(Clone)]
pub struct HostClient {
    opts: Arc<HostOptions>,
    shared: Arc<StdMutex<Shared>>,
}

impl HostClient {
    pub fn new(opts: HostOptions) -> Self {
        Self {
            opts: Arc::new(opts),
            shared: Arc::new(StdMutex::new(Shared {
                next_id: 1,
                ..Default::default()
            })),
        }
    }

    pub fn running(&self) -> bool {
        self.shared.lock().unwrap().running.is_some()
    }

    fn start(&self) -> Result<(Arc<Mutex<ChildStdin>>, u64), String> {
        let mut shared = self.shared.lock().unwrap();
        if let Some(r) = &shared.running {
            return Ok((r.stdin.clone(), r.generation));
        }
        let mut command = Command::new(&self.opts.binary);
        command
            .arg("--root")
            .arg(&self.opts.root)
            .arg("--data")
            .arg(&self.opts.data)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        #[cfg(windows)]
        {
            // CREATE_NO_WINDOW: the host is a console binary; no flashing console.
            command.creation_flags(0x0800_0000);
        }
        let mut child = command
            .spawn()
            .map_err(|e| format!("phantombot could not start: {e}"))?;
        let stdin = child.stdin.take().ok_or("phantombot has no stdin")?;
        let stdout = child.stdout.take().ok_or("phantombot has no stdout")?;
        let stderr = child.stderr.take().ok_or("phantombot has no stderr")?;
        shared.generation += 1;
        let generation = shared.generation;
        let stdin = Arc::new(Mutex::new(stdin));
        // The hello must be the host's first line. Its write lock is taken
        // before the host is published, so a concurrent call waits for it.
        let mut hello_lock = stdin
            .clone()
            .try_lock_owned()
            .map_err(|_| "phantombot stdin is busy".to_string())?;
        let child = Arc::new(Mutex::new(child));
        shared.running = Some(Running {
            stdin: stdin.clone(),
            child,
            generation,
        });
        drop(shared);

        let hello = json!({"hello": {"appKey": self.opts.app_key}}).to_string() + "\n";
        tokio::spawn(async move {
            let _ = hello_lock.write_all(hello.as_bytes()).await;
            let _ = hello_lock.flush().await;
        });
        let this = self.clone();
        tokio::spawn(async move {
            let mut lines = BufReader::new(stdout).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                this.on_line(&line);
            }
            this.exited(generation, "phantombot stopped");
        });
        let log = self.opts.clone();
        tokio::spawn(async move {
            let mut lines = BufReader::new(stderr).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                (log.on_log)(line);
            }
        });
        Ok((stdin, generation))
    }

    fn exited(&self, generation: u64, reason: &str) {
        let mut shared = self.shared.lock().unwrap();
        if shared.running.as_ref().map(|r| r.generation) != Some(generation) {
            return;
        }
        shared.running = None;
        shared.turns.clear();
        let ids: Vec<u64> = shared
            .pending
            .iter()
            .filter(|(_, (g, _))| *g == generation)
            .map(|(id, _)| *id)
            .collect();
        for id in ids {
            if let Some((_, tx)) = shared.pending.remove(&id) {
                let _ = tx.send(Err(("host_exited".into(), reason.into())));
            }
        }
    }

    fn on_line(&self, line: &str) {
        let Ok(message) = serde_json::from_str::<Value>(line) else {
            return;
        };
        match message.get("event").and_then(Value::as_str) {
            Some("turn") => {
                if let Some(turn_id) = message.get("turnId").and_then(Value::as_str) {
                    if self.shared.lock().unwrap().turns.contains(turn_id) {
                        (self.opts.on_event)(HostEvent::Turn {
                            turn_id: turn_id.to_string(),
                            data: message.get("data").cloned().unwrap_or(Value::Null),
                        });
                    }
                }
                return;
            }
            Some("phantomchat") => {
                if let Some(persona) = message.get("persona").and_then(Value::as_str) {
                    (self.opts.on_event)(HostEvent::Channel {
                        persona: persona.to_string(),
                        data: message.get("data").cloned().unwrap_or(Value::Null),
                    });
                }
                return;
            }
            _ => {}
        }
        let Some(id) = message.get("id").and_then(Value::as_u64) else {
            return;
        };
        let Some((_, tx)) = self.shared.lock().unwrap().pending.remove(&id) else {
            return;
        };
        let reply = match message.get("error") {
            Some(err) if !err.is_null() => Err((
                err.get("code")
                    .and_then(Value::as_str)
                    .unwrap_or("internal")
                    .to_string(),
                err.get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("failed")
                    .to_string(),
            )),
            _ => Ok(message.get("result").cloned().unwrap_or(Value::Null)),
        };
        let _ = tx.send(reply);
    }

    /// One request. A `persona.turn` streams its events to `on_event` until
    /// it settles. Never fails: errors come back as `{ok: false, error}`.
    pub async fn call(&self, method: &str, params: Value) -> Value {
        let turn_id = (method == "persona.turn")
            .then(|| {
                params
                    .get("turnId")
                    .and_then(Value::as_str)
                    .map(str::to_string)
            })
            .flatten();
        let (stdin, generation) = match self.start() {
            Ok(s) => s,
            Err(message) => return failure("host_exited", &message),
        };
        let (tx, rx) = oneshot::channel();
        let id = {
            let mut shared = self.shared.lock().unwrap();
            if let Some(t) = &turn_id {
                if !shared.turns.insert(t.clone()) {
                    return failure("invalid_argument", &format!("turn {t} is already running"));
                }
            }
            let id = shared.next_id;
            shared.next_id += 1;
            shared.pending.insert(id, (generation, tx));
            id
        };
        let line = json!({"id": id, "method": method, "params": params}).to_string() + "\n";
        let written = {
            let mut w = stdin.lock().await;
            match w.write_all(line.as_bytes()).await {
                Ok(()) => w.flush().await,
                Err(e) => Err(e),
            }
        };
        let result = if written.is_err() {
            self.shared.lock().unwrap().pending.remove(&id);
            failure("host_exited", "phantombot is not running")
        } else {
            match rx.await {
                Ok(Ok(value)) => ok(value),
                Ok(Err((code, message))) => failure(&code, &message),
                Err(_) => failure("host_exited", "phantombot stopped"),
            }
        };
        if let Some(t) = turn_id {
            self.shared.lock().unwrap().turns.remove(&t);
        }
        result
    }

    /// Close stdin so the host cancels its turns and releases the root, then
    /// kill it if it has not gone within `grace`.
    pub async fn shutdown(&self, grace: Duration) {
        let running = self.shared.lock().unwrap().running.take();
        let Some(running) = running else {
            return;
        };
        let _ = running.stdin.lock().await.shutdown().await;
        drop(running.stdin);
        let mut child = running.child.lock().await;
        if tokio::time::timeout(grace, child.wait()).await.is_err() {
            let _ = child.kill().await;
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    /// A fake host in sh: echoes the hello on stderr, answers `info` with its
    /// params, streams one event for `persona.turn`, errors on `boom`, exits
    /// on `die`.
    fn fake_host(dir: &std::path::Path) -> PathBuf {
        let script = dir.join("fake-host");
        std::fs::write(
            &script,
            r#"#!/bin/sh
read hello
echo "$hello" >&2
while read line; do
  id=$(echo "$line" | sed 's/.*"id":\([0-9]*\).*/\1/')
  case "$line" in
    *'"method":"die"'*) exit 3 ;;
    *'"method":"persona.turn"'*)
      echo '{"event":"turn","turnId":"t1","data":"hi"}'
      echo '{"event":"turn","turnId":"other","data":"not mine"}'
      echo '{"event":"phantomchat","persona":"kai","data":{"running":true}}'
      echo "{\"id\":$id,\"result\":\"done\"}" ;;
    *'"method":"persona.brain"'*) echo "{\"id\":$id,\"error\":{\"code\":\"not_found\",\"message\":\"no persona\"}}" ;;
    *) echo "{\"id\":$id,\"result\":{\"echo\":$id}}" ;;
  esac
done
"#,
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        script
    }

    /// A hung host fails the test instead of hanging CI.
    async fn within<T>(f: impl std::future::Future<Output = T>) -> T {
        tokio::time::timeout(Duration::from_secs(5), f)
            .await
            .expect("the host answered in time")
    }

    type Recorded<T> = Arc<StdMutex<Vec<T>>>;

    fn client(dir: &std::path::Path) -> (HostClient, Recorded<HostEvent>, Recorded<String>) {
        let events = Arc::new(StdMutex::new(vec![]));
        let logs = Arc::new(StdMutex::new(vec![]));
        let (e, l) = (events.clone(), logs.clone());
        let c = HostClient::new(HostOptions {
            binary: fake_host(dir),
            root: dir.join("phantombot"),
            data: dir.to_path_buf(),
            app_key: Some("a2V5".into()),
            on_event: Box::new(move |ev| e.lock().unwrap().push(ev)),
            on_log: Box::new(move |line| l.lock().unwrap().push(line)),
        });
        (c, events, logs)
    }

    #[tokio::test]
    async fn speaks_json_lines_and_streams_only_its_turns() {
        let dir = tempfile::tempdir().unwrap();
        let (c, events, logs) = client(dir.path());
        assert!(!c.running());
        assert_eq!(
            within(c.call("info", json!({}))).await,
            ok(json!({"echo": 1}))
        );
        assert!(c.running());
        assert_eq!(
            within(c.call("persona.brain", json!({"persona": "x"}))).await,
            failure("not_found", "no persona")
        );
        assert_eq!(
            within(c.call("persona.turn", json!({"turnId": "t1"}))).await,
            ok(json!("done"))
        );
        let events = events.lock().unwrap().clone();
        assert_eq!(
            events,
            vec![
                HostEvent::Turn {
                    turn_id: "t1".into(),
                    data: json!("hi")
                },
                HostEvent::Channel {
                    persona: "kai".into(),
                    data: json!({"running": true})
                },
            ]
        );
        assert_eq!(logs.lock().unwrap()[0], r#"{"hello":{"appKey":"a2V5"}}"#);
        c.shutdown(Duration::from_secs(2)).await;
        assert!(!c.running());
    }

    #[tokio::test]
    async fn a_dead_host_fails_pending_calls_and_restarts_on_next_use() {
        let dir = tempfile::tempdir().unwrap();
        let (c, _, _) = client(dir.path());
        let died = within(c.call("die", json!({}))).await;
        assert_eq!(died["ok"], json!(false));
        assert_eq!(died["error"]["code"], json!("host_exited"));
        assert_eq!(within(c.call("info", json!({}))).await["ok"], json!(true));
    }

    #[test]
    fn request_checks() {
        assert!(check_request("info", None, false).is_ok());
        assert!(check_request("vault.get", None, false).is_err());
        assert!(
            check_request("info", None, true).is_err(),
            "engine method on the desktop path"
        );
        assert!(check_request("desktop.embeddings.get", Some(json!({"args": []})), true).is_ok());
        assert!(check_request("info", Some(json!([1])), false).is_err());
        let big = json!({"x": "a".repeat(MAX_REQUEST_BYTES)});
        assert_eq!(
            check_request("info", Some(big), false).unwrap_err(),
            failure("invalid_argument", "request too large")
        );
    }
}
