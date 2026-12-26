//! The desktop app's engine side in one piece (`app/host/host.ts` and
//! `router.ts`): the engine on the app's own root, the `desktop.*` services
//! around it, and one [`Host::call`] for both. It replaces the sidecar process,
//! so there is no line protocol: a call is a call, and events go to `on_event`.

use std::{
    path::PathBuf,
    sync::{Arc, Mutex},
};

use futures_util::FutureExt;
use serde_json::{json, Value};

use super::{
    cipher::{decode_app_key, AppKeyCipher},
    lock,
    services::{is_desktop_method, Background, DesktopServices, DesktopServicesOptions},
    CallError, CallResult, EngineCall, Log,
};
use crate::{
    engine::{
        dispatch::{Dispatcher, Emit, ToolRunner},
        phantomchat::ChannelListener,
        Engine,
    },
    engine_scope::LogSink,
    log,
};

pub struct HostOptions {
    /// The engine's root: `<app data>/phantombot`. The app's phantoms never
    /// touch a phantombot installed on the same PC.
    pub root: PathBuf,
    /// The app's data dir: the desktop settings files.
    pub data_dir: PathBuf,
    /// The OS keystore's app key, base64. `None` = no keystore, so no key is
    /// ever stored.
    pub app_key: Option<String>,
    /// The answer to `info`.
    pub info: Value,
    pub run_tool: Option<ToolRunner>,
    /// Runs a phantom's PhantomChat channel. `None` = channels cannot start.
    pub listen: Option<ChannelListener>,
    pub on_event: Emit,
    /// The engine's redacted JSON log lines.
    pub log_sink: Option<LogSink>,
}

pub struct Host {
    dispatcher: Arc<Dispatcher>,
    services: Arc<DesktopServices>,
    background: Mutex<Option<Background>>,
}

impl Host {
    /// Opens the root, which only one engine may own, and starts the background
    /// jobs and the channels on the caller's tokio runtime.
    pub fn open(options: HostOptions) -> Result<Host, CallError> {
        let engine = Engine::open(&options.root.to_string_lossy(), options.log_sink)?;
        let dispatcher = Dispatcher::new(engine, options.info, options.on_event, options.run_tool);
        if let Some(listen) = options.listen {
            dispatcher.host_channels(listen);
            let dispatcher = dispatcher.clone();
            // Contacts answer as soon as the app is up, not on the first call.
            tokio::spawn(async move { dispatcher.autostart_channels().await });
        }
        let call: EngineCall = {
            let dispatcher = dispatcher.clone();
            Arc::new(move |method, params| {
                let (dispatcher, method) = (dispatcher.clone(), method.to_owned());
                async move { dispatcher.call(&method, params).await }.boxed()
            })
        };
        let line: Log = {
            let dispatcher = dispatcher.clone();
            Arc::new(move |line| {
                let _ = dispatcher.engine().run(None, || {
                    log::info(line, &[]);
                    Ok(())
                });
            })
        };
        let app_key = decode_app_key(options.app_key.as_deref());
        let services = DesktopServices::new(DesktopServicesOptions::new(
            options.data_dir,
            options.root,
            call,
            Arc::new(AppKeyCipher::new(app_key.as_ref().map(|key| &key[..]))),
            line,
        ));
        let services = services.map_err(|e| CallError::new("internal", e.to_string()))?;
        Ok(Host {
            background: Mutex::new(Some(services.start_background())),
            dispatcher,
            services,
        })
    }

    /// Answers one request of the page. A `desktop.*` method takes its
    /// positional arguments as `{args: [...]}`.
    pub async fn call(&self, method: &str, params: Value) -> CallResult {
        let params = match params {
            Value::Null => json!({}),
            Value::Object(_) => params,
            _ => {
                return Err(CallError::new(
                    "invalid_argument",
                    "params must be an object",
                ))
            }
        };
        if is_desktop_method(method) {
            let args = params["args"].as_array().cloned().unwrap_or_default();
            let answer = self.services.desktop(method, &args).await;
            return answer.map_err(|message| CallError::new("internal", message));
        }
        let dispatcher = &self.dispatcher;
        let run = |method: &str, params| {
            let method = method.to_owned();
            async move { dispatcher.call(&method, params).await }
        };
        self.services.phantombot(method, params, run).await
    }

    /// Stops the background jobs, cancels what runs, waits for it to end and
    /// releases the root.
    pub async fn close(&self) {
        drop(lock(&self.background).take());
        self.dispatcher.close().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{engine::dispatch::HostEvent, engine_scope::LogSink};

    fn open(dir: &std::path::Path, app_key: Option<&str>) -> Result<Host, CallError> {
        let quiet: LogSink = Arc::new(|_: &str| {});
        Host::open(HostOptions {
            root: dir.join("phantombot"),
            data_dir: dir.to_owned(),
            app_key: app_key.map(str::to_owned),
            info: json!({"phantombot": "1.2.3"}),
            run_tool: None,
            listen: None,
            on_event: Arc::new(|_| {}),
            log_sink: Some(quiet),
        })
    }

    #[tokio::test]
    async fn engine_and_desktop_methods_share_one_entrance() {
        let dir = tempfile::tempdir().unwrap();
        let host = open(dir.path(), None).unwrap();
        let info = host.call("info", Value::Null).await.unwrap();
        assert_eq!(info, json!({"phantombot": "1.2.3"}));
        let enabled = host.call("desktop.localTools.enabled", json!({}));
        assert_eq!(enabled.await.unwrap(), json!([]));
        let owner = json!({"args": ["a".repeat(64)]});
        let state = host.call("desktop.localTools.setOwner", owner).await;
        assert_eq!(state.unwrap()["capability"]["t"], "capability");
        for (method, params, message) in [
            ("vault.get", json!({}), "unknown method vault.get"),
            ("desktop.nope", json!({}), "unknown method desktop.nope"),
            ("info", json!([]), "params must be an object"),
        ] {
            let e = host.call(method, params).await.unwrap_err();
            assert_eq!(
                (e.code.as_str(), &*e.message),
                ("invalid_argument", message)
            );
        }
    }

    /// The services reach the engine through the same dispatcher.
    #[tokio::test]
    async fn a_new_phantom_goes_through_the_services_to_the_engine() {
        let dir = tempfile::tempdir().unwrap();
        let host = open(dir.path(), None).unwrap();
        let ana = json!({"persona": "ana"});
        host.call("personas.create", ana.clone()).await.unwrap();
        assert_eq!(host.call("personas.exists", ana).await.unwrap(), true);
        let home = dir.path().join("phantombot/data/phantombot/personas/ana");
        assert!(home.is_dir());
    }

    #[tokio::test]
    async fn one_host_owns_the_root_until_it_closes() {
        let dir = tempfile::tempdir().unwrap();
        let host = open(dir.path(), None).unwrap();
        assert_eq!(open(dir.path(), None).err().unwrap().code, "root_locked");
        host.close().await;
        host.close().await;
        let e = host.call("personas.list", json!({})).await.unwrap_err();
        assert_eq!(e.code, "engine_closed");
        open(dir.path(), None).unwrap().close().await;
    }

    #[tokio::test]
    async fn opening_the_app_starts_the_channels_that_have_an_allowlist() {
        use crate::channels::phantomchat::persona_store::tests::fresh;

        let dir = tempfile::tempdir().unwrap();
        let host = open(dir.path(), None).unwrap();
        for persona in ["ana", "bob"] {
            let bot = json!({"persona": persona});
            host.call("personas.create", bot).await.unwrap();
        }
        let ana = json!({"persona": "ana"});
        let chain = json!({"brain": {"chain": ["native"]}});
        let settings = json!({"persona": "ana", "config": chain});
        host.call("persona.configure", settings).await.unwrap();
        let allow = json!({"persona": "ana", "npub": fresh().npub, "relays": ["wss://a.test"]});
        host.call("persona.phantomchat.allow", allow).await.unwrap();
        host.close().await;

        let (heard, mut events) = tokio::sync::mpsc::unbounded_channel();
        let quiet: LogSink = Arc::new(|_: &str| {});
        let host = Host::open(HostOptions {
            root: dir.path().join("phantombot"),
            data_dir: dir.path().to_owned(),
            app_key: None,
            info: json!({}),
            run_tool: None,
            listen: Some(Arc::new(|_, signal, ready| {
                ready();
                while !signal.is_aborted() {
                    std::thread::sleep(std::time::Duration::from_millis(2));
                }
                Ok(())
            })),
            on_event: Arc::new(move |event| heard.send(event).unwrap()),
            log_sink: Some(quiet),
        });
        let host = host.unwrap();
        for state in ["starting", "running"] {
            let HostEvent::Channel { persona, data } = events.recv().await.unwrap() else {
                panic!("not a channel event");
            };
            assert_eq!((persona.as_str(), &data["state"]), ("ana", &json!(state)));
        }
        let status = host.call("persona.phantomchat.status", ana).await;
        assert_eq!(status.unwrap()["state"], "running");
        host.close().await;
    }
}
