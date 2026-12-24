//! Own blocking channel turns independently of the transport receive future.

use tokio::{sync::oneshot, task::JoinSet};

use crate::turn::harness::AbortSignal;

pub struct TurnWorkers {
    shutdown: AbortSignal,
    workers: JoinSet<()>,
}

impl TurnWorkers {
    /// Share the daemon signal with both receivers so they can close together.
    pub fn new(shutdown: AbortSignal) -> Self {
        Self {
            shutdown,
            workers: JoinSet::new(),
        }
    }

    /// Combine per-turn cancellation with daemon shutdown before invoking the
    /// turn. The transport uses the returned signal to guard delivery and can
    /// drop the receiver when it stops.
    pub fn spawn<T: Send + 'static>(
        &mut self,
        turn_signal: AbortSignal,
        run: impl FnOnce(AbortSignal) -> T + Send + 'static,
    ) -> Option<(AbortSignal, oneshot::Receiver<T>)> {
        while let Some(result) = self.workers.try_join_next() {
            if let Err(error) = result {
                eprintln!("Channel turn worker exited: {error}");
            }
        }
        if self.shutdown.is_aborted() {
            return None;
        }
        let effective = AbortSignal::any([self.shutdown.clone(), turn_signal]);
        let (send, receive) = oneshot::channel();
        let worker_signal = effective.clone();
        self.workers
            .spawn_blocking(crate::engine_scope::inherit_scope(move || {
                let _ = send.send(run(worker_signal));
            }));
        Some((effective, receive))
    }

    /// Stop new admission, cancel active turns and let them persist interrupted
    /// history before the daemon releases its lock.
    pub async fn shutdown(&mut self, reason: &str) {
        self.shutdown.abort_with_reason(reason);
        while let Some(result) = self.workers.join_next().await {
            if let Err(error) = result {
                eprintln!("Channel turn worker exited: {error}");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{sync::mpsc, time::Duration};

    #[test]
    fn dropping_transport_receiver_does_not_skip_shutdown_drain() {
        tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap()
            .block_on(async {
                let mut workers = TurnWorkers::new(AbortSignal::new());
                let (persisted, history) = mpsc::channel();
                let (started, ready) = oneshot::channel();
                let (send_signal, reply) = workers
                    .spawn(AbortSignal::new(), move |effective| {
                        started.send(()).unwrap();
                        let deadline = std::time::Instant::now() + Duration::from_secs(2);
                        while !effective.is_aborted() && std::time::Instant::now() < deadline {
                            std::thread::sleep(Duration::from_millis(1));
                        }
                        persisted.send(effective.abort_reason()).unwrap();
                    })
                    .unwrap();
                ready.await.unwrap();
                drop(reply);
                workers.shutdown("daemon shutdown").await;
                assert_eq!(
                    history.try_recv().unwrap().as_deref(),
                    Some("daemon shutdown")
                );
                assert!(send_signal.is_aborted());
                assert!(workers.spawn(AbortSignal::new(), |_| ()).is_none());
            });
    }
}
