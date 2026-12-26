//! The typing / recording indicator of a running turn (`emitOpeningIndicator`,
//! `createIndicatorKeepalive` and the refresh throttle in
//! `src/channels/core/engine.ts`).
//!
//! The turn runs on a blocking worker, so timers are threads, and every tick is
//! sent from a thread of its own: a slow or hung send must not hold up the turn.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::engine_scope::inherit_scope;

/// `OPENING_INDICATOR_REEMIT_MS`.
pub const OPENING_INDICATOR_REEMIT_MS: u64 = 600;

/// `setTimeout` / `setInterval`, injectable so tests drive the clock.
pub trait Timers: Send + Sync {
    fn after(&self, delay: Duration, run: Box<dyn FnOnce() + Send>) -> Timer;
    fn every(&self, period: Duration, run: Box<dyn Fn() + Send>) -> Timer;
    /// `Date.now()`.
    fn now_ms(&self) -> u64 {
        crate::js::now_ms() as u64
    }
}

/// A scheduled callback. Dropping it cancels the callback; one already running
/// finishes.
#[must_use]
pub struct Timer(#[allow(dead_code)] Box<dyn Send>);

impl Timer {
    pub fn new(cancel_on_drop: impl Send + 'static) -> Self {
        Self(Box::new(cancel_on_drop))
    }
}

/// The real clock.
pub struct ThreadTimers;

impl Timers for ThreadTimers {
    fn after(&self, delay: Duration, run: Box<dyn FnOnce() + Send>) -> Timer {
        let (alive, cancelled) = channel::<()>();
        std::thread::spawn(inherit_scope(move || {
            if cancelled.recv_timeout(delay) == Err(RecvTimeoutError::Timeout) {
                run();
            }
        }));
        Timer::new(alive)
    }

    fn every(&self, period: Duration, run: Box<dyn Fn() + Send>) -> Timer {
        let (alive, cancelled) = channel::<()>();
        std::thread::spawn(inherit_scope(move || {
            while cancelled.recv_timeout(period) == Err(RecvTimeoutError::Timeout) {
                run();
            }
        }));
        Timer::new(alive)
    }
}

/// `emitOpeningIndicator`: one tick now and one more shortly after. The first
/// races the connection (on PhantomChat it is an event no relay stores), and on
/// a fast turn it is the only one, so a single dropped tick would show nothing.
pub fn emit_opening_indicator(
    timers: &dyn Timers,
    send_status: impl Fn() + Send + 'static,
) -> Timer {
    send_status();
    timers.after(
        Duration::from_millis(OPENING_INDICATOR_REEMIT_MS),
        Box::new(send_status),
    )
}

/// `createIndicatorKeepalive`: ticks through the gaps where a harness is silent
/// for a good reason (thinking without streaming it, or running a tool) and the
/// app would otherwise expire the dots after about five seconds.
pub struct IndicatorKeepalive {
    timers: Arc<dyn Timers>,
    period: Duration,
    tick: Arc<dyn Fn() + Send + Sync>,
    running: Mutex<Option<Timer>>,
}

impl IndicatorKeepalive {
    pub fn new(
        timers: Arc<dyn Timers>,
        period: Duration,
        tick: impl Fn() + Send + Sync + 'static,
    ) -> Self {
        Self {
            timers,
            period,
            tick: Arc::new(tick),
            running: Mutex::new(None),
        }
    }

    pub fn start(&self) {
        self.lock().get_or_insert_with(|| {
            let tick = self.tick.clone();
            self.timers.every(self.period, Box::new(move || tick()))
        });
    }

    pub fn stop(&self) {
        *self.lock() = None;
    }

    pub fn is_running(&self) -> bool {
        self.lock().is_some()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Option<Timer>> {
        self.running.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// Sends the ticks, in order, off the caller's thread. A tick asked for while
/// one is still waiting to go out is the same tick.
pub struct StatusSender {
    throttle: Duration,
    waiting: Arc<AtomicBool>,
    /// The queue (`None` once closed) and when the last tick was asked for.
    queue: Mutex<(Option<Sender<()>>, Option<Instant>)>,
}

impl StatusSender {
    /// `send(true)` is a tick. `send(false)` runs once, after [`close`], so a
    /// channel that can clear its dots does it at once.
    ///
    /// [`close`]: StatusSender::close
    pub fn new(throttle: Duration, send: impl Fn(bool) + Send + 'static) -> Self {
        let (queue, ticks) = channel::<()>();
        let waiting = Arc::new(AtomicBool::new(false));
        let asked = waiting.clone();
        std::thread::spawn(inherit_scope(move || {
            for () in ticks {
                // Cleared by `close`, which makes a tick still queued a no-op.
                if asked.swap(false, Ordering::SeqCst) {
                    send(true);
                }
            }
            send(false);
        }));
        Self {
            throttle,
            waiting,
            queue: Mutex::new((Some(queue), None)),
        }
    }

    /// A tick now.
    pub fn pulse(&self) {
        self.tick(Duration::ZERO);
    }

    /// `refreshIndicator`: a tick unless one went out within the throttle.
    pub fn refresh(&self) {
        self.tick(self.throttle);
    }

    fn tick(&self, spacing: Duration) {
        let mut queue = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        if queue.1.is_some_and(|last| last.elapsed() < spacing) {
            return;
        }
        let Some(tx) = &queue.0 else { return };
        if !self.waiting.swap(true, Ordering::SeqCst) {
            let _ = tx.send(());
        }
        queue.1 = Some(Instant::now());
    }

    /// The turn is over: no tick is sent from here on.
    pub fn close(&self) {
        let mut queue = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        queue.0 = None;
        self.waiting.store(false, Ordering::SeqCst);
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, AtomicUsize};

    type Callback = Box<dyn Fn() + Send>;

    /// Callbacks that run when the test says so.
    #[derive(Default, Clone)]
    pub(crate) struct FakeTimers {
        next: Arc<AtomicUsize>,
        clock: Arc<AtomicU64>,
        pub live: Arc<Mutex<Vec<(usize, Duration, Callback)>>>,
    }

    struct Cancel(FakeTimers, usize);

    impl Drop for Cancel {
        fn drop(&mut self) {
            self.0.live.lock().unwrap().retain(|(id, ..)| *id != self.1);
        }
    }

    impl FakeTimers {
        fn add(&self, delay: Duration, run: Callback) -> Timer {
            let id = self.next.fetch_add(1, Ordering::SeqCst);
            self.live.lock().unwrap().push((id, delay, run));
            Timer::new(Cancel(self.clone(), id))
        }

        pub fn delays(&self) -> Vec<u64> {
            let live = self.live.lock().unwrap();
            live.iter().map(|(_, d, _)| d.as_millis() as u64).collect()
        }

        pub fn advance(&self, ms: u64) {
            self.clock.fetch_add(ms, Ordering::SeqCst);
        }

        pub fn fire(&self) {
            for (_, _, run) in self.live.lock().unwrap().iter() {
                run();
            }
        }
    }

    impl Timers for FakeTimers {
        fn after(&self, delay: Duration, run: Box<dyn FnOnce() + Send>) -> Timer {
            let run = Mutex::new(Some(run));
            let once = move || {
                if let Some(run) = run.lock().unwrap().take() {
                    run();
                }
            };
            self.add(delay, Box::new(once))
        }
        fn every(&self, period: Duration, run: Box<dyn Fn() + Send>) -> Timer {
            self.add(period, run)
        }
        fn now_ms(&self) -> u64 {
            self.clock.load(Ordering::SeqCst)
        }
    }

    fn counter() -> (Arc<AtomicUsize>, impl Fn() + Send + Sync + 'static) {
        let n = Arc::new(AtomicUsize::new(0));
        let m = n.clone();
        (n, move || {
            m.fetch_add(1, Ordering::SeqCst);
        })
    }

    #[test]
    fn the_opening_indicator_ticks_at_once_and_exactly_once_more() {
        let timers = FakeTimers::default();
        let (ticks, tick) = counter();
        let _opening = emit_opening_indicator(&timers, tick);
        assert_eq!(ticks.load(Ordering::SeqCst), 1);
        assert_eq!(timers.delays(), [OPENING_INDICATOR_REEMIT_MS]);
        timers.fire();
        timers.fire();
        assert_eq!(ticks.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn a_finished_turn_cancels_the_second_opening_tick() {
        let timers = FakeTimers::default();
        let (ticks, tick) = counter();
        drop(emit_opening_indicator(&timers, tick));
        timers.fire();
        assert_eq!(ticks.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn the_keepalive_ticks_only_between_start_and_stop() {
        let timers = FakeTimers::default();
        let (ticks, tick) = counter();
        let period = Duration::from_secs(1);
        let keepalive = IndicatorKeepalive::new(Arc::new(timers.clone()), period, tick);
        keepalive.stop();
        timers.fire();
        assert!(!keepalive.is_running());
        assert_eq!(ticks.load(Ordering::SeqCst), 0);
        keepalive.start();
        keepalive.start();
        assert_eq!(timers.delays(), [1000]);
        timers.fire();
        timers.fire();
        assert_eq!(ticks.load(Ordering::SeqCst), 2);
        keepalive.stop();
        timers.fire();
        assert_eq!(ticks.load(Ordering::SeqCst), 2);
        keepalive.start();
        assert!(keepalive.is_running());
        timers.fire();
        assert_eq!(ticks.load(Ordering::SeqCst), 3);
    }

    #[test]
    fn thread_timers_run_and_cancel() {
        let (tx, rx) = channel();
        let again = tx.clone();
        let every = ThreadTimers.every(
            Duration::from_millis(1),
            Box::new(move || {
                let _ = again.send("every");
            }),
        );
        let wait = Duration::from_secs(10);
        assert_eq!(rx.recv_timeout(wait), Ok("every"));
        assert_eq!(rx.recv_timeout(wait), Ok("every"));
        drop(every);
        let late = tx.clone();
        drop(ThreadTimers.after(
            Duration::from_secs(3600),
            Box::new(move || {
                let _ = late.send("cancelled");
            }),
        ));
        let _once = ThreadTimers.after(
            Duration::from_millis(1),
            Box::new(move || {
                let _ = tx.send("once");
            }),
        );
        // Ends when every sender is gone, so a cancelled timer let go too.
        let rest: Vec<_> = std::iter::from_fn(|| rx.recv_timeout(wait).ok()).collect();
        assert_eq!(rest.iter().filter(|r| **r == "once").count(), 1);
        assert!(!rest.contains(&"cancelled"));
    }

    #[test]
    fn ticks_are_throttled_and_end_with_one_stop() {
        let (tx, rx) = channel();
        let status = StatusSender::new(Duration::from_secs(3600), move |on| {
            let _ = tx.send(on);
        });
        let wait = Duration::from_secs(10);
        status.pulse();
        assert_eq!(rx.recv_timeout(wait), Ok(true));
        status.refresh();
        status.pulse();
        assert_eq!(rx.recv_timeout(wait), Ok(true));
        status.close();
        status.pulse();
        status.close();
        assert_eq!(rx.iter().collect::<Vec<_>>(), [false]);
    }

    #[test]
    fn a_hung_tick_neither_blocks_the_turn_nor_piles_up() {
        let (release, gate) = channel::<()>();
        let (tx, rx) = channel();
        let status = StatusSender::new(Duration::ZERO, move |on| {
            let _ = tx.send(on);
            if on {
                let _ = gate.recv();
            }
        });
        status.pulse();
        assert_eq!(rx.recv_timeout(Duration::from_secs(10)), Ok(true));
        for _ in 0..50 {
            status.refresh();
        }
        // Closed with one still waiting: it is dropped, not sent late.
        status.close();
        release.send(()).unwrap();
        assert_eq!(rx.iter().collect::<Vec<_>>(), [false]);
    }
}
