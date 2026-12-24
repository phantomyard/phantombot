//! Shared run-lock and shutdown lifecycle for native channel listeners.

use std::{future::Future, io, path::Path};

use futures_util::{future, stream::FuturesUnordered, StreamExt};
use tokio::sync::{watch, Mutex};

use crate::{
    run_lock::{acquire_run_lock, LockConflict, LockHandle},
    turn::harness::AbortSignal,
};

use super::turn_workers::TurnWorkers;

pub(crate) struct DaemonLifecycle {
    /// `None` when an application hosts the channel: its engine holds the lock.
    lock: Option<LockHandle>,
    shutdown: AbortSignal,
    listener_shutdown: watch::Sender<bool>,
    pub workers: Mutex<TurnWorkers>,
}

impl DaemonLifecycle {
    pub fn acquire(path: &Path) -> Result<Self, LockConflict> {
        Ok(Self::new(Some(acquire_run_lock(path)?)))
    }

    /// One persona's channel inside an application ([`super::hosted`]).
    pub fn hosted() -> Self {
        Self::new(None)
    }

    fn new(lock: Option<LockHandle>) -> Self {
        let shutdown = AbortSignal::new();
        Self {
            lock: lock,
            listener_shutdown: watch::channel(false).0,
            workers: Mutex::new(TurnWorkers::new(shutdown.clone())),
            shutdown,
        }
    }

    /// TypeScript's `embedded`.
    pub fn is_hosted(&self) -> bool {
        self.lock.is_none()
    }

    pub fn shutdown_signal(&self) -> AbortSignal {
        self.shutdown.clone()
    }

    pub async fn wait_for_shutdown(&self) {
        let mut shutdown = self.listener_shutdown.subscribe();
        let _ = shutdown.wait_for(|requested| *requested).await;
    }

    fn request_shutdown(&self) {
        self.shutdown.abort_with_reason("daemon shutdown");
        self.listener_shutdown.send_replace(true);
    }

    /// Keep the lock held until listeners and their detached turns finish.
    pub async fn supervise(
        &self,
        listeners: FuturesUnordered<impl Future<Output = Result<(), String>>>,
    ) -> Result<(), String> {
        let shutdown = shutdown_event().map_err(|error| error.to_string())?;
        self.drain(listeners, shutdown).await
    }

    /// Run the listeners until they end or `shutdown` does, then finish turns.
    pub async fn drain(
        &self,
        mut listeners: FuturesUnordered<impl Future<Output = Result<(), String>>>,
        shutdown: impl Future<Output = io::Result<()>>,
    ) -> Result<(), String> {
        let mut shutdown = std::pin::pin!(shutdown);
        let mut failure = None;
        while !listeners.is_empty() {
            if !self.shutdown.is_aborted() {
                match future::select(shutdown.as_mut(), listeners.next()).await {
                    future::Either::Left((result, _)) => {
                        self.request_shutdown();
                        failure = result.err().map(|error| error.to_string());
                    }
                    future::Either::Right((result, _)) => {
                        if let Some(Err(error)) = result {
                            self.request_shutdown();
                            failure = Some(error);
                        }
                    }
                }
            } else if let Some(Err(error)) = listeners.next().await {
                failure.get_or_insert(error);
            }
        }
        self.request_shutdown();
        self.workers.lock().await.shutdown("daemon shutdown").await;
        failure.map_or(Ok(()), Err)
    }
}

#[cfg(unix)]
fn shutdown_event() -> io::Result<impl Future<Output = io::Result<()>>> {
    use tokio::signal::unix::{signal, SignalKind};

    let mut interrupt = signal(SignalKind::interrupt())?;
    let mut terminate = signal(SignalKind::terminate())?;
    Ok(async move {
        let interrupt = std::pin::pin!(interrupt.recv());
        let terminate = std::pin::pin!(terminate.recv());
        future::select(interrupt, terminate).await;
        Ok(())
    })
}

#[cfg(windows)]
fn shutdown_event() -> io::Result<impl Future<Output = io::Result<()>>> {
    use tokio::signal::windows::{ctrl_break, ctrl_c};

    let mut interrupt = ctrl_c()?;
    let mut terminate = ctrl_break()?;
    Ok(async move {
        let interrupt = std::pin::pin!(interrupt.recv());
        let terminate = std::pin::pin!(terminate.recv());
        future::select(interrupt, terminate).await;
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::FutureExt;
    use std::cell::Cell;

    #[test]
    fn listener_failure_cancels_siblings_before_releasinglock() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("run.lock");
        let daemon = DaemonLifecycle::acquire(&path).unwrap();
        assert!(DaemonLifecycle::acquire(&path).is_err());
        let sibling_stopped = Cell::new(false);
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                let listeners = FuturesUnordered::new();
                listeners.push(future::ready(Err("listener failed".into())).boxed_local());
                listeners.push(
                    async {
                        daemon.wait_for_shutdown().await;
                        assert!(daemon.shutdown.is_aborted());
                        assert!(DaemonLifecycle::acquire(&path).is_err());
                        sibling_stopped.set(true);
                        Ok(())
                    }
                    .boxed_local(),
                );
                assert_eq!(
                    daemon.drain(listeners, future::pending()).await,
                    Err("listener failed".into())
                );
            });
        assert!(sibling_stopped.get());
        drop(daemon);
        assert!(DaemonLifecycle::acquire(&path).is_ok());
    }
}
