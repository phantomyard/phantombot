//! Shell side of the phantombot engine: opens it in this process on first use
//! and checks every page request before it gets there. No Tauri types, so the
//! tests drive the real engine without a window.
//!
//! The host is per app: its root is `<app data>/phantombot`, so the app's
//! personas, encrypted vaults and memory never touch a phantombot installed
//! on the same machine, and the engine's root lock refuses a second writer.

use phantomyard_engine::{
    desktop::{
        cipher::{decode_app_key, AppKeyCipher},
        host::{Host, HostOptions as EngineOptions},
        switch::Switch,
    },
    engine::{dispatch::Emit, phantomchat::ChannelListener},
    engine_scope::LogSink,
    native::local::tool_runner,
    paths,
    version::VERSION,
};
use serde_json::{json, Value};
use std::{
    path::PathBuf,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::Duration,
};
use tokio::sync::watch;

use crate::methods::{is_desktop_method, is_phantombot_method, MAX_REQUEST_BYTES};

/// How long a call waits for a shutdown that outlived its `grace`.
const REOPEN_WAIT: Duration = Duration::from_secs(10);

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

pub struct HostOptions {
    /// Engine root: `<app data>/phantombot`.
    pub root: PathBuf,
    /// App data dir: the desktop settings files.
    pub data: PathBuf,
    /// The OS-keystore app key. None = no keystore.
    pub app_key: Option<String>,
    /// The old desktop app's phantoms and settings, taken over before the
    /// engine first opens its root.
    pub switch: Option<Arc<Switch>>,
    /// Runs a phantom's PhantomChat channel.
    pub listen: Option<ChannelListener>,
    /// Events of running turns and of the hosted channels.
    pub on_event: Emit,
    /// One line of the engine's redacted JSON log.
    pub on_log: LogSink,
}

#[derive(Clone)]
pub struct HostClient {
    opts: Arc<HostOptions>,
    open: Arc<Mutex<Option<Arc<Host>>>>,
    /// True while a shutdown still holds the root.
    closing: Arc<watch::Sender<bool>>,
}

impl HostClient {
    pub fn new(opts: HostOptions) -> Self {
        Self {
            opts: Arc::new(opts),
            open: Arc::default(),
            closing: Arc::new(watch::Sender::new(false)),
        }
    }

    fn slot(&self) -> MutexGuard<'_, Option<Arc<Host>>> {
        self.open.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn running(&self) -> bool {
        self.slot().is_some()
    }

    /// The open engine. Opens it on first use, and again after a shutdown.
    fn host(&self) -> Result<Arc<Host>, String> {
        let mut slot = self.slot();
        if let Some(host) = &*slot {
            return Ok(host.clone());
        }
        let opts = &self.opts;
        if let Some(switch) = &opts.switch {
            let key = decode_app_key(opts.app_key.as_deref());
            switch.take_store(&AppKeyCipher::new(key.as_deref().map(|key| &key[..])))?;
        }
        let host = Host::open(EngineOptions {
            root: opts.root.clone(),
            data_dir: opts.data.clone(),
            app_key: opts.app_key.clone(),
            info: json!({"phantombot": VERSION}),
            run_tool: Some(tool_runner(paths::home())),
            listen: opts.listen.clone(),
            on_event: opts.on_event.clone(),
            log_sink: Some(opts.on_log.clone()),
        });
        let host = host.map_err(|e| format!("phantombot could not start: {}", e.message))?;
        Ok(slot.insert(Arc::new(host)).clone())
    }

    /// One request. A `persona.turn` streams its events to `on_event` until
    /// it settles. Never fails: errors come back as `{ok: false, error}`.
    pub async fn call(&self, method: &str, params: Value) -> Value {
        let mut closing = self.closing.subscribe();
        let _ = tokio::time::timeout(REOPEN_WAIT, closing.wait_for(|closing| !closing)).await;
        let host = match self.host() {
            Ok(host) => host,
            Err(message) => return failure("host_exited", &message),
        };
        let method = method.to_owned();
        // Its own task: a bug in one call must not take the window down.
        match tokio::spawn(async move { host.call(&method, params).await }).await {
            Ok(Ok(value)) => ok(value),
            Ok(Err(e)) => failure(&e.code, &e.message),
            Err(_) => failure("internal", "the call failed unexpectedly"),
        }
    }

    /// Cancels what runs and releases the root, waiting `grace` at most.
    pub async fn shutdown(&self, grace: Duration) {
        let host = {
            let mut slot = self.slot();
            let Some(host) = slot.take() else {
                return;
            };
            self.closing.send_replace(true);
            host
        };
        // Its own task, so it still ends when it takes longer than `grace`.
        let done = self.closing.clone();
        let closing = tokio::spawn(async move {
            // Another task inside: a panic must not leave `closing` set.
            let _ = tokio::spawn(async move { host.close().await }).await;
            done.send_replace(false);
        });
        let _ = tokio::time::timeout(grace, closing).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use phantomyard_engine::engine::dispatch::HostEvent;

    /// A hung engine fails the test instead of hanging CI.
    async fn within<T>(f: impl std::future::Future<Output = T>) -> T {
        tokio::time::timeout(Duration::from_secs(30), f)
            .await
            .expect("the engine answered in time")
    }

    type Recorded<T> = Arc<Mutex<Vec<T>>>;

    fn client(dir: &std::path::Path) -> (HostClient, Recorded<HostEvent>, Recorded<String>) {
        let (events, logs) = (Recorded::default(), Recorded::default());
        let (e, l) = (events.clone(), logs.clone());
        let c = HostClient::new(HostOptions {
            root: dir.join("phantombot"),
            data: dir.to_path_buf(),
            app_key: None,
            switch: None,
            listen: None,
            on_event: Arc::new(move |ev| e.lock().unwrap().push(ev)),
            on_log: Arc::new(move |line: &str| l.lock().unwrap().push(line.to_owned())),
        });
        (c, events, logs)
    }

    #[tokio::test]
    async fn the_engine_opens_on_first_use_and_answers_both_kinds_of_method() {
        let dir = tempfile::tempdir().unwrap();
        let (c, _, _) = client(dir.path());
        assert!(!c.running());
        assert!(!dir.path().join("phantombot").exists());
        assert_eq!(
            within(c.call("info", json!({}))).await,
            ok(json!({"phantombot": VERSION}))
        );
        assert!(c.running());
        assert_eq!(
            within(c.call("persona.brain", json!({"persona": "x"}))).await["error"]["code"],
            "persona_not_found"
        );
        assert_eq!(
            within(c.call("desktop.localTools.enabled", json!({"args": []}))).await,
            ok(json!([]))
        );
        c.shutdown(Duration::from_secs(30)).await;
        assert!(!c.running());
    }

    #[tokio::test]
    async fn a_local_tool_runs_on_this_pc() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("note.txt"), "hello from disk").unwrap();
        let (c, _, _) = client(dir.path());
        let args = json!({"path": dir.path().join("note.txt")});
        let run = json!({"callId": "c1", "tool": "read", "args": args});
        let answer = within(c.call("tools.run", run)).await;
        assert_eq!(answer["value"]["output"], "hello from disk", "{answer}");
        c.shutdown(Duration::from_secs(30)).await;
    }

    #[tokio::test]
    async fn a_shutdown_releases_the_root_and_the_next_call_opens_it_again() {
        let dir = tempfile::tempdir().unwrap();
        let (c, _, _) = client(dir.path());
        let (other, _, _) = client(dir.path());
        assert_eq!(within(c.call("info", json!({}))).await["ok"], true);
        let refused = within(other.call("info", json!({}))).await;
        assert_eq!(refused["error"]["code"], "host_exited");
        assert!(!other.running());

        within(c.shutdown(Duration::from_secs(30))).await;
        within(c.shutdown(Duration::from_secs(30))).await;
        assert_eq!(within(other.call("info", json!({}))).await["ok"], true);
        within(other.shutdown(Duration::from_secs(30))).await;
        assert_eq!(within(c.call("info", json!({}))).await["ok"], true);
        within(c.shutdown(Duration::from_secs(30))).await;
    }

    #[tokio::test]
    async fn a_call_during_a_slow_shutdown_waits_and_opens_the_engine_again() {
        let dir = tempfile::tempdir().unwrap();
        let (c, _, _) = client(dir.path());
        assert_eq!(within(c.call("info", json!({}))).await["ok"], true);
        // Given up on after one poll: the close has not run yet.
        tokio::select! {
            biased;
            () = c.shutdown(Duration::from_secs(30)) => panic!("closed at once"),
            () = async {} => {}
        }
        assert!(!c.running());
        let answer = within(c.call("info", json!({}))).await;
        assert_eq!(answer["ok"], true, "{answer}");
        within(c.shutdown(Duration::from_secs(30))).await;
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
