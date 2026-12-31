//! The loop that drives one core, on a thread of its own. The connections run on that
//! thread too; only the store has another one.
use std::net::{IpAddr, UdpSocket};
use std::path::Path;
use std::thread::JoinHandle;
use std::time::Duration;

use nostr::secp256k1::rand::rngs::OsRng;
use nostr::Keys;
use phantomyard_chat_core::store::StoreError;
use phantomyard_chat_core::{Change, Clock, Core, Input, Outside, Store};
use tokio::sync::mpsc::{channel, unbounded_channel, UnboundedReceiver, UnboundedSender};
use tokio::time::{interval, sleep, MissedTickBehavior};

use crate::sockets::{follow_list, Wires};
use crate::{SqliteStore, SystemClock};

/// Where the app and the phantoms find the same list of relays.
pub const RELAY_LIST: &str = "https://chat.phantomyard.ai/relays.json";

/// How often to look whether the device has slept or has another network. No system
/// call tells that everywhere.
const LOOK: Duration = Duration::from_secs(5);
/// The clock went on for so much longer than we did: the device was asleep.
const SLEPT_MS: u64 = 20_000;

/// One account that is connected. Dropping it closes everything and forgets the key;
/// what was handed to the store is still written.
pub struct Running {
    inputs: Option<UnboundedSender<Input>>,
    worker: Option<JoinHandle<()>>,
}

impl Running {
    /// `relays` is the list that came with the app, and `list` the address of the
    /// published one. `show` is called on the thread of the loop: it must not wait, and
    /// must not drop the `Running`.
    pub fn start(
        file: &Path,
        keys: Keys,
        relays: &[&str],
        list: &str,
        show: impl FnMut(Change) + Send + 'static,
    ) -> Result<Self, StoreError> {
        Self::start_at(file, keys, relays, list, local_address, show)
    }

    fn start_at(
        file: &Path,
        keys: Keys,
        relays: &[&str],
        list: &str,
        address: impl Fn() -> Option<IpAddr> + Send + 'static,
        show: impl FnMut(Change) + Send + 'static,
    ) -> Result<Self, StoreError> {
        let failed = |why: &str| StoreError(why.into());
        let core = Core::new(keys, relays).ok_or_else(|| failed("no relay in the list"))?;
        // Fails when the app has chosen one already, which is just as good.
        #[allow(deprecated)] // as in the engine
        let _ = rustls::crypto::ring::default_provider().install_default();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|_| failed("the system gives no room for connections"))?;
        let (answers, stored) = unbounded_channel();
        let store = SqliteStore::open(file, move |answer| {
            let _ = answers.send(answer);
        })?;
        let (inputs, told) = unbounded_channel();
        let list = list.to_owned();
        let work = move || runtime.block_on(work(core, store, told, stored, list, address, show));
        Ok(Self {
            inputs: Some(inputs),
            worker: Some(std::thread::spawn(work)),
        })
    }

    /// After [`Change::Stopped`] nothing happens any more.
    pub fn tell(&self, input: Input) {
        if let Some(inputs) = &self.inputs {
            let _ = inputs.send(input);
        }
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        self.inputs = None;
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

async fn work(
    mut core: Core,
    mut store: impl Store,
    mut told: UnboundedReceiver<Input>,
    mut stored: UnboundedReceiver<Input>,
    list: String,
    address: impl Fn() -> Option<IpAddr>,
    mut show: impl FnMut(Change),
) {
    let (hear, mut heard) = channel(64);
    let mut sockets = Wires::new(hear.clone());
    tokio::spawn(follow_list(list, hear));

    let clock = SystemClock;
    let mut here = address();
    let mut looked_at = clock.now_ms();
    let mut look = interval(LOOK);
    look.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut inputs = vec![Input::Start];
    if here.is_none() {
        inputs.push(Input::Network(false));
    }
    loop {
        for input in inputs.drain(..) {
            let mut out = Outside {
                store: &mut store,
                sockets: &mut sockets,
                clock: &clock,
                random: &mut OsRng,
            };
            core.handle(input, &mut out).into_iter().for_each(&mut show);
        }
        let wake = core.next_wake();
        let wait = wake.map(|at| Duration::from_millis(at.saturating_sub(clock.now_ms())));
        // What a person does goes first, and what relays send last.
        let input = tokio::select! {
            biased;
            input = told.recv() => match input {
                Some(input) => input,
                None => return,
            },
            answer = stored.recv() => match answer {
                Some(answer) => answer,
                None => {
                    // The store's thread has died, and with it every answer.
                    show(Change::Stopped);
                    return;
                }
            },
            _ = look.tick() => {
                let before = (looked_at, here);
                (looked_at, here) = (clock.now_ms(), address());
                happened(before, (looked_at, here))
            }
            _ = std::future::ready(()), if wait == Some(Duration::ZERO) => Input::Wake,
            Some((number, input)) = heard.recv() => {
                if !sockets.is_current(number) {
                    continue;
                }
                input
            }
            _ = sleep(wait.unwrap_or(LOOK)) => Input::Wake,
        };
        inputs.push(input);
    }
}

/// What the time and our address say about the last few seconds.
fn happened(before: (u64, Option<IpAddr>), now: (u64, Option<IpAddr>)) -> Input {
    if now.1 != before.1 {
        Input::Network(now.1.is_some())
    } else if now.0 > before.0 + SLEPT_MS {
        Input::Woke
    } else {
        // The clock may have been set back.
        Input::Wake
    }
}

/// The address with which this device would reach the internet, or `None` without a
/// network. This sends nothing: it only asks the system for the way there. The
/// addresses to reach are reserved for examples.
fn local_address() -> Option<IpAddr> {
    let ways = [("0.0.0.0:0", "192.0.2.1:9"), ("[::]:0", "[2001:db8::1]:9")];
    ways.into_iter().find_map(|(from, to)| {
        let socket = UdpSocket::bind(from).ok()?;
        socket.connect(to).ok()?;
        Some(socket.local_addr().ok()?.ip())
    })
}

#[cfg(test)]
mod tests;
