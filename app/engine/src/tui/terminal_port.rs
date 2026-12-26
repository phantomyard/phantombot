//! The production [`DriverPort`](super::driver::DriverPort): the real clock,
//! the real terminal and the host's job answers (R8b, `src/tui/index.tsx`).
//!
//! [`Driver`](super::driver::Driver) is deliberately free of a terminal: the
//! whole loop runs against a scripted port in tests. This is the other side of
//! that seam — what the app is mounted on when it runs for real:
//!
//! - the wall clock (`Date.now()`);
//! - **stdin**: a reader thread turns raw bytes into the chunks a `data`
//!   listener sees. Node decodes stdin with a `StringDecoder`, so a multi-byte
//!   character split across two reads is held back until its tail arrives,
//!   never emitted as replacement bytes; invalid bytes become U+FFFD. Each
//!   completed chunk is one [`Wake::Input`];
//! - **the host's job answers**: the receiving end of [`EngineHost`]'s answer
//!   channel is pumped onto the same wake queue as [`Wake::Answer`], so the
//!   loop waits on one channel rather than polling two;
//! - **resize**: a watcher thread reads the console size and sends
//!   [`Wake::Resize`] when it changed — the stand-in for Ink's `resize`
//!   event on stdout;
//! - **raw mode**: the terminal must hand over every keypress as a byte (^c
//!   included) and stop echoing it; [`RawMode`] is the guard that puts the
//!   saved settings back on drop. On Unix it is libuv's raw mode — exactly
//!   what Node's `setRawMode(true)` applies: `UV_TTY_MODE_RAW` keeps `OPOST`
//!   and sets `ONLCR`, so a plain `\n` written while raw (a panic message, a
//!   child's stderr) still returns the carriage (only `UV_TTY_MODE_IO` clears
//!   `OPOST`) — and on Windows it is the console mode pair plus virtual
//!   terminal input/processing for the frame's ANSI.
//! - **the prompt borrow**: [`StdinReader::pause`] / [`StdinReader::resume`]
//!   (wrapped as [`TerminalPort::pause_stdin`] / [`TerminalPort::resume_stdin`])
//!   are `setForwarding(false)` / `setForwarding(true)` in `stdinTap.ts`.
//!   While paused the reader holds NO read on stdin at all, so whatever
//!   borrows the terminal (an in-process prompt, `$EDITOR`, a child process)
//!   is the only reader of those bytes; `pause` returns only once the reader
//!   has parked. The loop waits on stdin and a wake-up signal TOGETHER (a
//!   self-pipe on Unix, an event on Windows), never inside a read that would
//!   have to be interrupted.
//!
//! Deliberately no signal ownership and no screen brackets: the boot bracket
//! (`super::boot`) and the prompt borrow (`super::stdin`) decide those, and
//! the loop only ever `write`s frame bytes through here.
//!
//! [`EngineHost`]: super::engine_host::EngineHost

use std::io::{self, Write};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use super::app_host::HostAnswer;
use super::driver::{DriverPort, Wake};
use super::terminal::TerminalSize;

/// One read from stdin (`64 * 1024` in Node; a keypress is a handful of
/// bytes, a paste is bounded by the read buffer either way).
pub const READ_CHUNK: usize = 4096;

/// How often the resize watcher compares the console size.
pub const RESIZE_POLL_MS: u64 = 100;

// ---------------------------------------------------------------------------
// The stdin decoder
// ---------------------------------------------------------------------------

/// A `StringDecoder('utf8')`: it holds back an incomplete trailing multi-byte
/// sequence until the rest of it arrives, and turns bytes that can never be a
/// character into U+FFFD (`\u{FFFD}`), as Node does.
#[derive(Debug, Default)]
pub struct Utf8Queue {
    pending: Vec<u8>,
}

impl Utf8Queue {
    pub fn new() -> Self {
        Self::default()
    }

    /// Feed one read. Returns the text it completed, or `None` when the read
    /// held nothing but the start of a character.
    pub fn push(&mut self, bytes: &[u8]) -> Option<String> {
        self.pending.extend_from_slice(bytes);
        let mut out = String::new();
        loop {
            match std::str::from_utf8(&self.pending) {
                Ok(text) => {
                    out.push_str(text);
                    self.pending.clear();
                    break;
                }
                Err(err) => {
                    let valid = err.valid_up_to();
                    // SAFETY: `valid_up_to` is by contract the length of the
                    // valid UTF-8 prefix.
                    out.push_str(std::str::from_utf8(&self.pending[..valid]).unwrap_or(""));
                    match err.error_len() {
                        // Bytes that cannot start a character: one
                        // replacement, then keep decoding what follows.
                        Some(bad) => {
                            out.push('\u{FFFD}');
                            self.pending.drain(..valid + bad);
                        }
                        // An incomplete sequence at the end: wait for the
                        // next read to complete it.
                        None => {
                            self.pending.drain(..valid);
                            break;
                        }
                    }
                }
            }
        }
        if out.is_empty() {
            None
        } else {
            Some(out)
        }
    }

    /// Bytes still waiting for the rest of a character.
    pub fn pending_len(&self) -> usize {
        self.pending.len()
    }

    /// `StringDecoder.end()`: on a clean EOF a truncated trailing sequence
    /// cannot ever be completed, so it becomes one U+FFFD instead of
    /// vanishing.
    pub fn end(&mut self) -> Option<String> {
        if self.pending.is_empty() {
            return None;
        }
        self.pending.clear();
        Some("\u{FFFD}".to_string())
    }
}

// ---------------------------------------------------------------------------
// The port
// ---------------------------------------------------------------------------

/// The real terminal end of the loop.
pub struct TerminalPort {
    wakes: Receiver<Wake>,
    out: Box<dyn Write + Send>,
    /// The stdin reader's pause switch; `None` for an injected port (tests)
    /// or a platform whose reader could not be started.
    stdin: Option<StdinReader>,
    waker: Sender<Wake>,
}

impl TerminalPort {
    /// A sender onto the loop's wake queue, for whatever changes the app from
    /// outside it (a chat token, a flow's question): send [`Wake::Changed`].
    pub fn waker(&self) -> Sender<Wake> {
        self.waker.clone()
    }

    /// The stdin pause switch, for a prompt borrow while the loop owns the port.
    pub fn stdin_reader(&self) -> Option<StdinReader> {
        self.stdin.clone()
    }

    /// Mount the port over the real stdin and stdout: `answers` is the
    /// receiving end [`EngineHost::new`](super::engine_host::EngineHost::new)
    /// returns. Spawns the stdin reader, the answer pump and the resize
    /// watcher — a thread that cannot be spawned is skipped, never fatal (the
    /// loop still ticks on its deadlines).
    ///
    /// The initial size is NEVER announced (matching Ink, which fires
    /// `resize` only on change): whoever mounts the driver seeds
    /// `Driver::new` with [`console_size`], or the first frame lays out at
    /// the default 80x24 until the first resize.
    pub fn start(answers: Receiver<HostAnswer>) -> Self {
        let (tx, rx) = mpsc::channel();
        let stdin = spawn_stdin_reader(tx.clone());
        spawn_answer_pump(answers, tx.clone());
        spawn_resize_watcher(tx.clone());
        TerminalPort {
            waker: tx,
            wakes: rx,
            out: Box::new(io::stdout()),
            stdin,
        }
    }

    /// The port over an injected wake channel and sink (tests).
    pub fn over(wakes: Receiver<Wake>, out: Box<dyn Write + Send>) -> Self {
        TerminalPort {
            wakes,
            out,
            stdin: None,
            waker: mpsc::channel().0,
        }
    }

    /// `setForwarding(false)`: stop reading stdin and return only once the
    /// reader is off the fd. Whatever borrows the terminal next (a prompt,
    /// `$EDITOR`, a child) is then its only reader; bytes typed meanwhile
    /// stay in the terminal until [`TerminalPort::resume_stdin`].
    pub fn pause_stdin(&self) {
        if let Some(reader) = &self.stdin {
            reader.pause();
        }
    }

    /// `setForwarding(true)`: read stdin again (a no-op when the reader never
    /// started, or is not paused).
    pub fn resume_stdin(&self) {
        if let Some(reader) = &self.stdin {
            reader.resume();
        }
    }
}

/// The screen is over: stop reading before whoever asks the next question on
/// this terminal (`init`'s own prompts, a `@clack` flow) starts to, or the
/// parked-at-EOF state the drop is called in would still hold the fd.
impl Drop for TerminalPort {
    fn drop(&mut self) {
        self.pause_stdin();
    }
}

impl DriverPort for TerminalPort {
    /// `Date.now()`.
    fn now_ms(&mut self) -> u64 {
        crate::js::now_ms() as u64
    }

    /// Wait up to `timeout_ms` (`None` = no deadline) for the next wake. A
    /// timeout — or a channel whose senders are all gone, so nothing can wake
    /// the loop again — is `None`; the loop then runs its timers and asks
    /// again.
    fn next_wake(&mut self, timeout_ms: Option<u64>) -> Option<Wake> {
        match timeout_ms {
            Some(ms) => self.wakes.recv_timeout(Duration::from_millis(ms)).ok(),
            None => self.wakes.recv().ok(),
        }
    }

    /// The frame diffs and screen brackets go straight to stdout, flushed:
    /// the next frame may be a spinner tick that must land now. A write that
    /// fails (a closed stdout, a dead pty) is dropped: the loop is about to
    /// end anyway and has nowhere to report it.
    fn write(&mut self, bytes: &str) {
        let _ = self.out.write_all(bytes.as_bytes());
        let _ = self.out.flush();
    }
}

// ---------------------------------------------------------------------------
// The stdin reader's pause switch
// ---------------------------------------------------------------------------

/// `setForwarding(false)` / `setForwarding(true)` (`stdinTap.ts`): the switch
/// the prompt borrow pulls so its own reader is not competing with ours.
///
/// A flag checked BETWEEN reads does not do: the thread would already be
/// blocked inside a read when the borrow starts. The reader therefore waits
/// on stdin and a wake-up signal together ([`Wakeup`]), and [`StdinReader::pause`]
/// only returns once the reader has parked — off the stdin fd entirely.
#[derive(Clone)]
pub struct StdinReader {
    gate: Arc<dyn Switch>,
}

impl StdinReader {
    /// Stop reading stdin; returns once the reader is parked. Bytes arriving
    /// while paused stay unread until [`StdinReader::resume`].
    pub fn pause(&self) {
        self.gate.pause();
    }

    /// Read stdin again; returns once the reader is back on the fd.
    pub fn resume(&self) {
        self.gate.resume();
    }
}

/// The object-safe half of [`Gate`] so [`StdinReader`] names no platform type.
trait Switch: Send + Sync {
    fn pause(&self);
    fn resume(&self);
}

/// The wake-up channel the reader blocks on while parked: a self-pipe on
/// Unix, an auto-reset event on Windows. `signal` runs on the loop thread
/// (`pause`/`resume`) and must never block; `wait` blocks the reader until one
/// signal arrived.
trait Wakeup: Send + Sync + 'static {
    fn signal(&self);
    fn wait(&self);
}

#[derive(Debug, Default)]
struct ReaderState {
    want_paused: bool,
    /// The reader is parked (or about to park): it holds no read on stdin.
    parked: bool,
    /// The reader thread has returned (EOF, a read error, a closed loop):
    /// nothing is left to park, so pause/resume release at once.
    done: bool,
}

/// The pause protocol, shared by both platforms: the state under one mutex,
/// the acknowledgement the caller waits on, and the platform wake-up.
struct Gate<W: Wakeup> {
    wakeup: W,
    state: Mutex<ReaderState>,
    parked_cv: Condvar,
}

impl<W: Wakeup> Gate<W> {
    fn new(wakeup: W) -> Self {
        Gate {
            wakeup,
            state: Mutex::new(ReaderState::default()),
            parked_cv: Condvar::new(),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, ReaderState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Called at the top of every loop iteration and after a wake-up: parks
    /// here while a pause is requested. Returns `true` when the reader was
    /// parked and has just been resumed (the loop re-checks and goes on).
    fn gate(&self) -> bool {
        let mut st = self.lock();
        if !st.want_paused {
            if st.parked {
                st.parked = false;
                self.parked_cv.notify_all();
            }
            return false;
        }
        st.parked = true;
        self.parked_cv.notify_all();
        drop(st);
        // Block on the wake-up channel only: nothing reads stdin until a
        // resume signal lands.
        self.wakeup.wait();
        true
    }

    fn wakeup(&self) -> &W {
        &self.wakeup
    }

    /// The reader thread has returned: release whoever waits on it, now or
    /// later.
    fn finish(&self) {
        let mut st = self.lock();
        st.done = true;
        self.parked_cv.notify_all();
    }
}

impl<W: Wakeup> Switch for Gate<W> {
    fn pause(&self) {
        let mut st = self.lock();
        if st.done || (st.want_paused && st.parked) {
            return;
        }
        st.want_paused = true;
        self.wakeup.signal();
        while !st.parked && !st.done {
            st = self.parked_cv.wait(st).unwrap_or_else(|e| e.into_inner());
        }
    }

    fn resume(&self) {
        let mut st = self.lock();
        if st.done || !st.want_paused {
            return;
        }
        st.want_paused = false;
        self.wakeup.signal();
        while st.parked && !st.done {
            st = self.parked_cv.wait(st).unwrap_or_else(|e| e.into_inner());
        }
    }
}

/// Read stdin on its own thread and send each decoded chunk as
/// [`Wake::Input`]: the `data` listener Node attaches in the TUI. Returns the
/// pause switch, or `None` when the reader could not be started.
#[cfg(unix)]
fn spawn_stdin_reader(tx: Sender<Wake>) -> Option<StdinReader> {
    unix_reader::spawn(tx)
}

#[cfg(windows)]
fn spawn_stdin_reader(tx: Sender<Wake>) -> Option<StdinReader> {
    windows_reader::spawn(tx)
}

#[cfg(not(any(unix, windows)))]
fn spawn_stdin_reader(_tx: Sender<Wake>) -> Option<StdinReader> {
    None
}

/// Unix: `poll` on stdin and a self-pipe, then `libc::read` straight off the
/// fd (never `io::stdin()`, whose lock and buffer a borrower would collide
/// with).
#[cfg(unix)]
mod unix_reader {
    use std::io;
    use std::os::unix::io::RawFd;
    use std::sync::mpsc::Sender;
    use std::sync::Arc;

    use super::{Gate, StdinReader, Utf8Queue, Wake, Wakeup, READ_CHUNK};

    /// The self-pipe: the reader polls stdin and `fd` together; `signal`
    /// writes one byte, `wait` reads it back.
    pub struct WakePipe {
        read: RawFd,
        write: RawFd,
    }

    impl WakePipe {
        fn new() -> io::Result<Self> {
            let mut fds = [0 as RawFd; 2];
            // SAFETY: `fds` has room for the two descriptors `pipe` writes.
            if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: `fds[1]` is a valid descriptor; F_GETFL/F_SETFL only
            // read and set its flags. The write side must never block a
            // caller of `pause`/`resume` (the loop thread).
            unsafe {
                let flags = libc::fcntl(fds[1], libc::F_GETFL);
                if flags >= 0 {
                    libc::fcntl(fds[1], libc::F_SETFL, flags | libc::O_NONBLOCK);
                }
                // Close-on-exec: a child process (`$EDITOR`, a harness) must
                // not inherit the wake pipe and keep it open.
                libc::fcntl(fds[0], libc::F_SETFD, libc::FD_CLOEXEC);
                libc::fcntl(fds[1], libc::F_SETFD, libc::FD_CLOEXEC);
            }
            Ok(WakePipe {
                read: fds[0],
                write: fds[1],
            })
        }

        fn fd(&self) -> RawFd {
            self.read
        }
    }

    impl Wakeup for WakePipe {
        fn signal(&self) {
            let byte = 1u8;
            // SAFETY: `write` is a non-blocking descriptor; one byte.
            unsafe {
                libc::write(self.write, &byte as *const u8 as *const _, 1);
            }
        }

        fn wait(&self) {
            let mut byte = 0u8;
            loop {
                // SAFETY: `read` is the blocking end of our own pipe.
                let n = unsafe { libc::read(self.read, &mut byte as *mut u8 as *mut _, 1) };
                if n >= 0 {
                    return;
                }
                // A signal interrupting the wait is retried; anything else
                // (a closed pipe) unblocks the caller.
                if io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
                    return;
                }
            }
        }
    }

    pub fn spawn(tx: Sender<Wake>) -> Option<StdinReader> {
        spawn_fd(libc::STDIN_FILENO, tx)
    }

    /// The reader over an explicit fd: tests hand it a pipe.
    pub fn spawn_fd(fd: RawFd, tx: Sender<Wake>) -> Option<StdinReader> {
        let wakeup = WakePipe::new().ok()?;
        let gate = Arc::new(Gate::new(wakeup));
        let control = Arc::clone(&gate);
        let spawned = std::thread::Builder::new()
            .name("tui-stdin".to_string())
            .spawn(move || {
                run(fd, tx, Arc::clone(&control));
                control.finish();
            });
        spawned.ok()?;
        Some(StdinReader { gate })
    }

    fn run(fd: RawFd, tx: Sender<Wake>, gate: Arc<Gate<WakePipe>>) {
        let mut queue = Utf8Queue::new();
        let mut buf = [0u8; READ_CHUNK];
        loop {
            // Parked while paused: no read is held on stdin.
            if gate.gate() {
                continue;
            }
            let mut fds = [
                libc::pollfd {
                    fd,
                    events: libc::POLLIN,
                    revents: 0,
                },
                libc::pollfd {
                    fd: gate.wakeup().fd(),
                    events: libc::POLLIN,
                    revents: 0,
                },
            ];
            // SAFETY: two initialised pollfd entries, no timeout.
            let ready = unsafe { libc::poll(fds.as_mut_ptr(), 2, -1) };
            if ready < 0 {
                if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return;
            }
            if fds[1].revents != 0 {
                // A pause or resume signal: consume its byte, then re-check
                // the gate at the top of the loop.
                gate.wakeup().wait();
                continue;
            }
            if fds[0].revents == 0 {
                continue;
            }
            // SAFETY: the fd is readable and `buf` is READ_CHUNK bytes; read
            // straight from the fd (no std lock or buffer in the way).
            let n = unsafe { libc::read(fd, buf.as_mut_ptr() as *mut _, buf.len()) };
            if n < 0 {
                if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return;
            }
            // EOF, or a hangup: the terminal is gone. A half character still
            // held back becomes one replacement character, as
            // `StringDecoder.end()` does.
            if n == 0 {
                if let Some(chunk) = queue.end() {
                    let _ = tx.send(Wake::Input(chunk));
                }
                return;
            }
            if let Some(chunk) = queue.push(&buf[..n as usize]) {
                if tx.send(Wake::Input(chunk)).is_err() {
                    return;
                }
            }
        }
    }
}

/// Windows: `WaitForMultipleObjects` on the console input handle and an
/// auto-reset event, then `GetNumberOfConsoleInputEvents` + `ReadConsoleInputW`
/// over only the records already queued.
#[cfg(windows)]
mod windows_reader {
    use std::ffi::c_void;
    use std::io;
    use std::sync::mpsc::Sender;
    use std::sync::Arc;

    use super::{Gate, StdinReader, Wake, Wakeup};

    #[link(name = "kernel32")]
    extern "system" {
        fn GetStdHandle(which: u32) -> *mut c_void;
        fn CreateEventW(
            attrs: *mut c_void,
            manual_reset: i32,
            initial: i32,
            name: *const u16,
        ) -> *mut c_void;
        fn SetEvent(event: *mut c_void) -> i32;
        fn WaitForSingleObject(event: *mut c_void, ms: u32) -> u32;
        fn WaitForMultipleObjects(
            count: u32,
            handles: *const *mut c_void,
            wait_all: i32,
            ms: u32,
        ) -> u32;
        fn GetNumberOfConsoleInputEvents(input: *mut c_void, count: *mut u32) -> i32;
        fn ReadConsoleInputW(
            input: *mut c_void,
            records: *mut InputRecord,
            len: u32,
            read: *mut u32,
        ) -> i32;
    }

    const STD_INPUT_HANDLE: u32 = (-10i32) as u32;
    const INFINITE: u32 = u32::MAX;
    const WAIT_OBJECT_0: u32 = 0;
    /// `INPUT_RECORD::EventType` for a keyboard record.
    const KEY_EVENT: u16 = 0x0001;
    /// `VK_MENU` — the Alt key. Its key-UP is the record that carries an
    /// Alt-code character, so it is the one key-up kept.
    const VK_MENU: u16 = 0x0012;
    /// The most console records one read takes (never more than queued).
    const RECORD_BATCH: usize = 64;

    /// `KEY_EVENT_RECORD`.
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct KeyEventRecord {
        key_down: i32,
        repeat_count: u16,
        virtual_key_code: u16,
        virtual_scan_code: u16,
        unicode_char: u16,
        control_key_state: u32,
    }

    /// The `Event` union of `INPUT_RECORD` (16 bytes, four-byte aligned).
    #[repr(C)]
    #[derive(Clone, Copy)]
    union InputEvent {
        key: KeyEventRecord,
        _raw: [u32; 4],
    }

    /// `INPUT_RECORD`.
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct InputRecord {
        event_type: u16,
        _pad: u16,
        event: InputEvent,
    }

    const EMPTY_RECORD: InputRecord = InputRecord {
        event_type: 0,
        _pad: 0,
        event: InputEvent { _raw: [0; 4] },
    };

    /// The console input handle, carried into the reader thread.
    struct ConsoleInput(*mut c_void);

    // SAFETY: the console input handle is valid from any thread.
    unsafe impl Send for ConsoleInput {}

    /// An auto-reset event standing in for the wake pipe.
    pub struct EventWake {
        event: *mut c_void,
    }

    // SAFETY: a kernel event handle is valid from any thread.
    unsafe impl Send for EventWake {}
    unsafe impl Sync for EventWake {}

    impl EventWake {
        fn new() -> io::Result<Self> {
            // SAFETY: null attributes and name = the default unnamed event.
            let event = unsafe { CreateEventW(std::ptr::null_mut(), 0, 0, std::ptr::null()) };
            if event.is_null() {
                return Err(io::Error::last_os_error());
            }
            Ok(EventWake { event })
        }

        fn handle(&self) -> *mut c_void {
            self.event
        }
    }

    impl Wakeup for EventWake {
        fn signal(&self) {
            // SAFETY: `event` is a live event handle.
            unsafe {
                SetEvent(self.event);
            }
        }

        fn wait(&self) {
            // SAFETY: `event` is a live event handle.
            unsafe {
                WaitForSingleObject(self.event, INFINITE);
            }
        }
    }

    pub fn spawn(tx: Sender<Wake>) -> Option<StdinReader> {
        // SAFETY: the standard input handle; a null or INVALID_HANDLE_VALUE
        // result means there is no console to read.
        let input = unsafe { GetStdHandle(STD_INPUT_HANDLE) };
        if input.is_null() || input as isize == -1 {
            return None;
        }
        let wakeup = EventWake::new().ok()?;
        let gate = Arc::new(Gate::new(wakeup));
        let control = Arc::clone(&gate);
        let input = ConsoleInput(input);
        let spawned = std::thread::Builder::new()
            .name("tui-stdin".to_string())
            .spawn(move || {
                let input = input;
                run(input, tx, Arc::clone(&control));
                control.finish();
            });
        spawned.ok()?;
        Some(StdinReader { gate })
    }

    fn run(input: ConsoleInput, tx: Sender<Wake>, gate: Arc<Gate<EventWake>>) {
        // A high surrogate that ended one read waits for its low half in the
        // next.
        let mut pending: Option<u16> = None;
        loop {
            if gate.gate() {
                continue;
            }
            let handles = [input.0, gate.wakeup().handle()];
            // SAFETY: two live handles, `wait_all` = 0 (any one), no timeout.
            let ready = unsafe { WaitForMultipleObjects(2, handles.as_ptr(), 0, INFINITE) };
            if ready == WAIT_OBJECT_0 {
                // Only the records already queued are read: `ReadConsoleInputW`
                // blocks until its whole count is filled, and the console
                // handle is signalled for ANY record (key-up, focus, mouse), so
                // a blocking read would sit inside the API where a pause signal
                // cannot reach it. libuv takes the same route.
                let mut available: u32 = 0;
                // SAFETY: `input.0` is the console input handle.
                if unsafe { GetNumberOfConsoleInputEvents(input.0, &mut available) } == 0 {
                    return;
                }
                if available == 0 {
                    continue;
                }
                let count = (available as usize).min(RECORD_BATCH);
                let mut records = [EMPTY_RECORD; RECORD_BATCH];
                let mut read: u32 = 0;
                // SAFETY: `records` has RECORD_BATCH entries and `count` is at
                // most that; only the first `read` are looked at below.
                let ok = unsafe {
                    ReadConsoleInputW(input.0, records.as_mut_ptr(), count as u32, &mut read)
                };
                if ok == 0 {
                    return;
                }
                let mut units: Vec<u16> = Vec::new();
                for record in &records[..(read as usize).min(RECORD_BATCH)] {
                    if record.event_type != KEY_EVENT {
                        continue;
                    }
                    // SAFETY: `event_type` says the union holds a key event.
                    let key = unsafe { record.event.key };
                    // A key-down carries its character; the one key-up that
                    // does is Alt's (`VK_MENU`), which is how an Alt-code is
                    // delivered. Everything else is not input: skipping it here
                    // means no read ever waits for a character behind it. A
                    // null input-control block keeps ^Z an ordinary character
                    // (std's own console read passes CTRL_Z_MASK and calls a
                    // zero-length read EOF).
                    let alt_code_release = key.key_down == 0
                        && key.virtual_key_code == VK_MENU
                        && key.unicode_char != 0;
                    if key.key_down == 0 && !alt_code_release {
                        continue;
                    }
                    if key.unicode_char == 0 {
                        continue;
                    }
                    let repeat = if key.repeat_count == 0 {
                        1
                    } else {
                        key.repeat_count
                    };
                    for _ in 0..repeat {
                        units.push(key.unicode_char);
                    }
                }
                if !units.is_empty() {
                    let text = utf16_chunk(&units, &mut pending);
                    if !text.is_empty() && tx.send(Wake::Input(text)).is_err() {
                        return;
                    }
                }
            } else if ready == WAIT_OBJECT_0 + 1 {
                // The wake event: pause/resume, re-checked at the loop top.
                continue;
            } else {
                return;
            }
        }
    }

    /// Console input is UTF-16: pair its surrogates and hold back a trailing
    /// high surrogate until the next read completes it, as `StringDecoder`
    /// does for bytes. An unpaired surrogate becomes U+FFFD.
    fn utf16_chunk(units: &[u16], pending: &mut Option<u16>) -> String {
        let mut all: Vec<u16> = Vec::with_capacity(units.len() + 1);
        if let Some(high) = pending.take() {
            all.push(high);
        }
        all.extend_from_slice(units);
        if let Some(&last) = all.last() {
            if (0xD800..=0xDBFF).contains(&last) {
                *pending = Some(last);
                all.pop();
            }
        }
        char::decode_utf16(all)
            .map(|r| r.unwrap_or('\u{FFFD}'))
            .collect()
    }
}

/// Forward the host's job answers onto the wake queue. The answer channel
/// closes when the host is dropped; the pump then ends rather than spinning.
fn spawn_answer_pump(answers: Receiver<HostAnswer>, tx: Sender<Wake>) {
    let spawned = std::thread::Builder::new()
        .name("tui-answers".to_string())
        .spawn(move || forward_answers(answers, tx));
    drop(spawned);
}

/// The pump's body, also called directly by tests.
fn forward_answers(answers: Receiver<HostAnswer>, tx: Sender<Wake>) {
    while let Ok(answer) = answers.recv() {
        if tx.send(Wake::Answer(answer)).is_err() {
            return;
        }
    }
}

/// Watch the console size and announce changes as [`Wake::Resize`].
fn spawn_resize_watcher(tx: Sender<Wake>) {
    let spawned = std::thread::Builder::new()
        .name("tui-resize".to_string())
        .spawn(move || {
            let mut last = console_size();
            loop {
                std::thread::sleep(Duration::from_millis(RESIZE_POLL_MS));
                let next = console_size();
                if let Some(size) = size_change(last, next) {
                    last = next;
                    let wake = Wake::Resize {
                        cols: size.columns,
                        rows: size.rows,
                    };
                    if tx.send(wake).is_err() {
                        return;
                    }
                }
            }
        });
    drop(spawned);
}

/// The size to announce, if any: a fresh reading that is real (a TTY) and
/// differs from the one before. Losing the terminal (a pipe, a closed pty) is
/// not a resize — the frame keeps the last size it was painted for.
pub fn size_change(prev: Option<TerminalSize>, next: Option<TerminalSize>) -> Option<TerminalSize> {
    let next = next?;
    if Some(next) == prev {
        return None;
    }
    Some(next)
}

/// `stdout.columns`/`stdout.rows`: the console's size, `None` when stdout is
/// not a terminal (Node reports undefined there).
pub fn console_size() -> Option<TerminalSize> {
    use std::io::IsTerminal;
    if !io::stdout().is_terminal() {
        return None;
    }
    raw_console_size()
}

// ---------------------------------------------------------------------------
// Raw mode
// ---------------------------------------------------------------------------

#[cfg(unix)]
mod tty {
    use std::cell::UnsafeCell;
    use std::io;
    use std::mem::MaybeUninit;
    use std::sync::atomic::{AtomicBool, Ordering};

    /// The termios raw mode replaced, kept where the FATAL-SIGNAL handler can
    /// reach it: a signal handler cannot drop the [`RawMode`] guard, so the
    /// handler `tcsetattr`s this copy itself (async-signal-safe) before it
    /// writes the restore bytes. Written once by [`remember_signal_termios`]
    /// (an Acquire/Release flag guards the cell), read only by the handler.
    struct SignalTermios(UnsafeCell<MaybeUninit<libc::termios>>);
    // SAFETY: the cell is written before the flag is set (Release) and read
    // only after the flag is seen (Acquire); the signal handler runs on the
    // same thread that armed it.
    unsafe impl Sync for SignalTermios {}
    static SIGNAL_TERMIOS: SignalTermios = SignalTermios(UnsafeCell::new(MaybeUninit::uninit()));
    static HAS_SIGNAL_TERMIOS: AtomicBool = AtomicBool::new(false);

    /// Keep `saved` for the signal handler: the tty to put back when the
    /// process is killed with SIGINT/SIGTERM while the app holds the screen.
    pub fn remember_signal_termios(saved: &libc::termios) {
        // SAFETY: the old value is never read again after this store, and the
        // flag published below orders any handler read after it.
        unsafe {
            (*SIGNAL_TERMIOS.0.get()).write(*saved);
        }
        HAS_SIGNAL_TERMIOS.store(true, Ordering::Release);
    }

    /// What the fatal-signal handler calls first: the termios STDIN had before
    /// raw mode, back on STDIN. A no-op when raw mode was never entered.
    pub fn restore_signal_termios() {
        restore_signal_termios_on(libc::STDIN_FILENO);
    }

    /// [`restore_signal_termios`] for `fd` (the pty test's own end).
    pub fn restore_signal_termios_on(fd: libc::c_int) {
        if !HAS_SIGNAL_TERMIOS.load(Ordering::Acquire) {
            return;
        }
        // SAFETY: the flag was set after the write, so the termios is valid.
        unsafe {
            let saved = (*SIGNAL_TERMIOS.0.get()).as_ptr();
            libc::tcsetattr(fd, libc::TCSANOW, saved);
        }
    }

    /// The saved terminal settings; dropping the guard puts them back, so
    /// every exit path (the loop's own, a panic unwind) restores the tty.
    pub struct RawMode {
        saved: libc::termios,
    }

    impl Drop for RawMode {
        fn drop(&mut self) {
            // SAFETY: `saved` came from tcgetattr on this same fd.
            unsafe {
                libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &self.saved);
            }
        }
    }

    /// Put stdin in raw mode: the rules libuv applies for
    /// `uv_tty_set_mode(UV_TTY_MODE_RAW)` — what Node's `setRawMode(true)`
    /// does. No line buffering, no echo, no signal generation (^c arrives as
    /// a byte like every other key), no input translation.
    ///
    /// The output side is libuv's RAW rule, not IO's: `OPOST` stays and
    /// `ONLCR` is turned ON, so a plain `\n` written while raw (a panic
    /// message, a child's stderr) still returns the carriage instead of
    /// staircasing. Only `UV_TTY_MODE_IO` makes the tty fully raw.
    pub fn enter_raw_mode() -> io::Result<RawMode> {
        let mut saved: libc::termios = unsafe { std::mem::zeroed() };
        // SAFETY: tcgetattr fills `saved` for the stdin fd.
        if unsafe { libc::tcgetattr(libc::STDIN_FILENO, &mut saved) } != 0 {
            return Err(io::Error::last_os_error());
        }
        let raw = raw_termios(&saved);
        // SAFETY: `raw` is a valid termios for the stdin fd.
        if unsafe { libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &raw) } != 0 {
            return Err(io::Error::last_os_error());
        }
        remember_signal_termios(&saved);
        Ok(RawMode { saved })
    }

    /// libuv's `UV_TTY_MODE_RAW` flags applied to `saved`: what Node's
    /// `setRawMode(true)` does to a tty. Kept pure so the signal-restore test
    /// can apply it to a pty without touching the process's own stdin.
    pub fn raw_termios(saved: &libc::termios) -> libc::termios {
        let mut raw = *saved;
        raw.c_lflag &= !(libc::ICANON | libc::ECHO | libc::ISIG | libc::IEXTEN);
        raw.c_iflag &= !(libc::IXON | libc::ICRNL | libc::BRKINT | libc::INPCK | libc::ISTRIP);
        raw.c_oflag |= libc::ONLCR;
        raw.c_cflag |= libc::CS8;
        raw.c_cc[libc::VMIN] = 1;
        raw.c_cc[libc::VTIME] = 0;
        raw
    }

    /// The console's rows and columns, straight from the terminal.
    pub fn raw_console_size() -> Option<super::TerminalSize> {
        let mut ws: libc::winsize = unsafe { std::mem::zeroed() };
        // SAFETY: TIOCGWINSZ fills the winsize struct for the stdout fd.
        let ok = unsafe { libc::ioctl(libc::STDOUT_FILENO, libc::TIOCGWINSZ, &mut ws) } == 0;
        if !ok || ws.ws_col == 0 || ws.ws_row == 0 {
            return None;
        }
        Some(super::TerminalSize {
            rows: usize::from(ws.ws_row),
            columns: usize::from(ws.ws_col),
        })
    }
}

#[cfg(windows)]
mod tty {
    /// Windows delivers Ctrl+C as a console event, never as a kill signal:
    /// there is no signal handler to put the console mode back.
    pub fn restore_signal_termios() {}

    use std::ffi::c_void;
    use std::io;

    #[link(name = "kernel32")]
    extern "system" {
        fn GetStdHandle(which: u32) -> *mut c_void;
        fn GetConsoleMode(handle: *mut c_void, mode: *mut u32) -> i32;
        fn SetConsoleMode(handle: *mut c_void, mode: u32) -> i32;
        fn GetConsoleScreenBufferInfo(
            handle: *mut c_void,
            info: *mut ConsoleScreenBufferInfo,
        ) -> i32;
    }

    const STD_INPUT_HANDLE: u32 = (-10i32) as u32;
    const STD_OUTPUT_HANDLE: u32 = (-11i32) as u32;
    const ENABLE_PROCESSED_INPUT: u32 = 0x0001;
    const ENABLE_LINE_INPUT: u32 = 0x0002;
    const ENABLE_ECHO_INPUT: u32 = 0x0004;
    const ENABLE_VIRTUAL_TERMINAL_INPUT: u32 = 0x0200;
    const ENABLE_VIRTUAL_TERMINAL_PROCESSING: u32 = 0x0004;

    #[repr(C)]
    #[derive(Default, Clone, Copy)]
    struct Coord {
        x: i16,
        y: i16,
    }

    #[repr(C)]
    #[derive(Default, Clone, Copy)]
    struct SmallRect {
        left: i16,
        top: i16,
        right: i16,
        bottom: i16,
    }

    #[repr(C)]
    #[derive(Default, Clone, Copy)]
    struct ConsoleScreenBufferInfo {
        size: Coord,
        cursor_position: Coord,
        attributes: u16,
        window: SmallRect,
        maximum_window_size: Coord,
    }

    fn handle(which: u32) -> io::Result<*mut c_void> {
        let h = unsafe { GetStdHandle(which) };
        if h.is_null() || h as isize == -1 {
            return Err(io::Error::last_os_error());
        }
        Ok(h)
    }

    /// The console's rows and columns (the visible window, not the buffer).
    pub fn raw_console_size() -> Option<super::TerminalSize> {
        let handle = handle(STD_OUTPUT_HANDLE).ok()?;
        let mut info = ConsoleScreenBufferInfo::default();
        // SAFETY: `info` is a correctly sized ConsoleScreenBufferInfo.
        let ok = unsafe { GetConsoleScreenBufferInfo(handle, &mut info) } != 0;
        if !ok {
            return None;
        }
        let columns = i32::from(info.window.right) - i32::from(info.window.left) + 1;
        let rows = i32::from(info.window.bottom) - i32::from(info.window.top) + 1;
        if columns <= 0 || rows <= 0 {
            return None;
        }
        Some(super::TerminalSize {
            rows: rows as usize,
            columns: columns as usize,
        })
    }

    /// The saved console modes; dropping the guard puts them back. Raw input
    /// is the console pair Node's `setRawMode(true)` sets (no line input, no
    /// echo, no processed input, virtual-terminal input so keys arrive as
    /// ANSI sequences), and the output side turns on virtual-terminal
    /// processing so the frame's ANSI is interpreted rather than printed.
    pub struct RawMode {
        input: *mut c_void,
        input_mode: u32,
        output: *mut c_void,
        output_mode: u32,
        output_was_enabled: bool,
    }

    impl Drop for RawMode {
        fn drop(&mut self) {
            // SAFETY: the handles are the ones read at entry.
            unsafe {
                SetConsoleMode(self.input, self.input_mode);
                if self.output_was_enabled {
                    SetConsoleMode(self.output, self.output_mode);
                }
            }
        }
    }

    pub fn enter_raw_mode() -> io::Result<RawMode> {
        let input = handle(STD_INPUT_HANDLE)?;
        let mut input_mode: u32 = 0;
        // SAFETY: `input` is the standard input handle.
        if unsafe { GetConsoleMode(input, &mut input_mode) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let raw = (input_mode & !(ENABLE_LINE_INPUT | ENABLE_ECHO_INPUT | ENABLE_PROCESSED_INPUT))
            | ENABLE_VIRTUAL_TERMINAL_INPUT;
        let output = handle(STD_OUTPUT_HANDLE)?;
        let mut output_mode: u32 = 0;
        // SAFETY: `output` is the standard output handle.
        let output_ok = unsafe { GetConsoleMode(output, &mut output_mode) } != 0;
        if output_ok {
            let with_ansi = output_mode | ENABLE_VIRTUAL_TERMINAL_PROCESSING;
            // SAFETY: `output` is the standard output handle.
            unsafe {
                SetConsoleMode(output, with_ansi);
            }
        }
        // SAFETY: `input` is the standard input handle.
        if unsafe { SetConsoleMode(input, raw) } == 0 {
            let err = io::Error::last_os_error();
            // The output mode was already changed above: put it back before
            // reporting the failure, or the caller has no guard to drop.
            if output_ok {
                // SAFETY: `output` is the standard output handle.
                unsafe {
                    SetConsoleMode(output, output_mode);
                }
            }
            return Err(err);
        }
        Ok(RawMode {
            input,
            input_mode,
            output,
            output_mode,
            output_was_enabled: output_ok,
        })
    }
}

#[cfg(not(any(unix, windows)))]
mod tty {
    use std::io;

    /// Platforms without a terminal mode to take: the TUI cannot run raw.
    pub struct RawMode;

    pub fn enter_raw_mode() -> io::Result<RawMode> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "raw mode is not supported on this platform",
        ))
    }

    pub fn raw_console_size() -> Option<super::TerminalSize> {
        None
    }

    /// No tty mode to put back on this platform.
    pub fn restore_signal_termios() {}
}

#[cfg(not(unix))]
pub use tty::restore_signal_termios;
pub use tty::{enter_raw_mode, RawMode};
#[cfg(unix)]
pub use tty::{
    raw_termios, remember_signal_termios, restore_signal_termios, restore_signal_termios_on,
};

/// The console size from the platform's own API (no TTY check: the caller
/// only asks on a terminal).
fn raw_console_size() -> Option<TerminalSize> {
    tty::raw_console_size()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    // --- the utf8 queue ---------------------------------------------------

    #[test]
    fn a_character_split_across_reads_is_held_back_until_its_tail_arrives() {
        let mut q = Utf8Queue::new();
        // the euro sign is E2 82 AC
        assert_eq!(q.push(&[0xE2, 0x82]), None);
        assert_eq!(q.pending_len(), 2);
        assert_eq!(q.push(&[0xAC]).as_deref(), Some("€"));
        assert_eq!(q.pending_len(), 0);
    }

    #[test]
    fn ascii_passes_straight_through_and_batches_stay_one_chunk() {
        let mut q = Utf8Queue::new();
        assert_eq!(q.push(b"\x1b[A").as_deref(), Some("\x1b[A"));
        assert_eq!(q.push(b""), None);
    }

    #[test]
    fn an_escape_sequence_split_across_reads_joins_up() {
        let mut q = Utf8Queue::new();
        assert_eq!(q.push(b"\x1b["), Some("\x1b[".to_string()));
        assert_eq!(q.push(b"1;5A"), Some("1;5A".to_string()));
    }

    #[test]
    fn bytes_that_can_never_be_a_character_become_replacement_characters() {
        let mut q = Utf8Queue::new();
        // 0xFF can never start a UTF-8 sequence
        assert_eq!(q.push(&[b'a', 0xFF, b'b']).as_deref(), Some("a\u{FFFD}b"));
    }

    #[test]
    fn an_incomplete_sequence_at_eof_becomes_one_replacement_character() {
        let mut q = Utf8Queue::new();
        assert_eq!(q.push(&[0xE2, 0x82]), None);
        assert_eq!(q.end().as_deref(), Some("\u{FFFD}"));
        assert_eq!(q.pending_len(), 0);
        assert_eq!(q.end(), None);
    }

    #[test]
    fn a_truncated_multibyte_sequence_is_pending_until_more_bytes_or_the_end() {
        let mut q = Utf8Queue::new();
        assert_eq!(q.push(&[0xE2, 0x82]), None);
        assert_eq!(q.pending_len(), 2);
        assert_eq!(q.end().as_deref(), Some("\u{FFFD}"));
        assert_eq!(q.pending_len(), 0);
    }

    // --- the wake channel -------------------------------------------------

    #[test]
    fn next_wake_times_out_to_none() {
        let (_tx, rx) = mpsc::channel();
        let mut port = TerminalPort::over(rx, Box::new(io::sink()));
        let started = std::time::Instant::now();
        assert!(port.next_wake(Some(20)).is_none());
        assert!(started.elapsed() >= Duration::from_millis(15));
    }

    #[test]
    fn next_wake_hands_over_the_queued_wakes_in_order() {
        let (tx, rx) = mpsc::channel();
        tx.send(Wake::Input("a".to_string())).unwrap();
        tx.send(Wake::Resize {
            cols: 120,
            rows: 40,
        })
        .unwrap();
        let mut port = TerminalPort::over(rx, Box::new(io::sink()));
        match port.next_wake(Some(1_000)) {
            Some(Wake::Input(chunk)) => assert_eq!(chunk, "a"),
            other => panic!("expected input, got {other:?}"),
        }
        match port.next_wake(Some(1_000)) {
            Some(Wake::Resize { cols, rows }) => assert_eq!((cols, rows), (120, 40)),
            other => panic!("expected resize, got {other:?}"),
        }
    }

    #[test]
    fn a_queued_wake_is_not_delayed_by_the_timeout() {
        let (tx, rx) = mpsc::channel();
        tx.send(Wake::Input("k".to_string())).unwrap();
        let mut port = TerminalPort::over(rx, Box::new(io::sink()));
        let started = std::time::Instant::now();
        assert!(port.next_wake(Some(5_000)).is_some());
        assert!(started.elapsed() < Duration::from_millis(500));
    }

    #[test]
    fn next_wake_is_none_once_every_sender_is_gone() {
        let (tx, rx) = mpsc::channel::<Wake>();
        drop(tx);
        let mut port = TerminalPort::over(rx, Box::new(io::sink()));
        assert!(port.next_wake(None).is_none());
    }

    #[test]
    fn the_answer_pump_forwards_each_answer_as_a_wake() {
        let (answers_tx, answers_rx) = mpsc::channel();
        let (wake_tx, wake_rx) = mpsc::channel();
        let pump = std::thread::spawn(move || forward_answers(answers_rx, wake_tx));
        answers_tx
            .send(HostAnswer::ServiceProbed(Some(true)))
            .unwrap();
        match wake_rx.recv_timeout(Duration::from_secs(1)) {
            Ok(Wake::Answer(HostAnswer::ServiceProbed(v))) => assert_eq!(v, Some(true)),
            other => panic!("expected the answer, got {other:?}"),
        }
        drop(answers_tx);
        pump.join().unwrap();
    }

    // --- the stdin reader's pause switch ---------------------------------

    #[cfg(unix)]
    fn input_pipe() -> (std::os::unix::io::RawFd, std::os::unix::io::RawFd) {
        let mut fds = [0 as std::os::unix::io::RawFd; 2];
        // SAFETY: `fds` has room for the two descriptors `pipe` writes.
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        (fds[0], fds[1])
    }

    #[cfg(unix)]
    fn pipe_write(fd: std::os::unix::io::RawFd, bytes: &[u8]) {
        // SAFETY: `fd` is the open write end of the test pipe.
        let n = unsafe { libc::write(fd, bytes.as_ptr() as *const _, bytes.len()) };
        assert_eq!(n as usize, bytes.len());
    }

    #[cfg(unix)]
    #[test]
    fn input_sent_while_paused_stays_unread_until_resume() {
        let (read_fd, write_fd) = input_pipe();
        let (tx, rx) = mpsc::channel();
        let reader = unix_reader::spawn_fd(read_fd, tx).expect("stdin reader");
        reader.pause();
        // Typed while the reader is parked: nothing is read from the fd.
        pipe_write(write_fd, b"typed\n");
        assert!(rx.recv_timeout(Duration::from_millis(150)).is_err());
        // Resumed: what waited on the fd arrives as the next chunk.
        reader.resume();
        match rx.recv_timeout(Duration::from_secs(2)) {
            Ok(Wake::Input(chunk)) => assert_eq!(chunk, "typed\n"),
            other => panic!("expected the paused input after resume, got {other:?}"),
        }
        // And the reader is live again.
        pipe_write(write_fd, b"after\n");
        match rx.recv_timeout(Duration::from_secs(2)) {
            Ok(Wake::Input(chunk)) => assert_eq!(chunk, "after\n"),
            other => panic!("expected the resumed input, got {other:?}"),
        }
        // Closing the writer ends the reader at EOF (the fd is read once
        // more; the pipe's read side is owned by the test after the thread
        // returns).
        // SAFETY: `write_fd` is this test's descriptor.
        unsafe { libc::close(write_fd) };
    }

    #[cfg(unix)]
    #[test]
    fn a_pause_is_acknowledged_even_when_already_paused_and_resume_is_idempotent() {
        let (read_fd, write_fd) = input_pipe();
        let (tx, rx) = mpsc::channel();
        let reader = unix_reader::spawn_fd(read_fd, tx).expect("stdin reader");
        reader.pause();
        reader.pause();
        pipe_write(write_fd, b"x");
        assert!(rx.recv_timeout(Duration::from_millis(100)).is_err());
        reader.resume();
        reader.resume();
        match rx.recv_timeout(Duration::from_secs(2)) {
            Ok(Wake::Input(chunk)) => assert_eq!(chunk, "x"),
            other => panic!("expected input after a single resume, got {other:?}"),
        }
        // SAFETY: `write_fd` is this test's descriptor.
        unsafe { libc::close(write_fd) };
    }

    #[cfg(unix)]
    #[test]
    fn pause_returns_after_the_reader_has_exited() {
        let (read_fd, write_fd) = input_pipe();
        let (tx, rx) = mpsc::channel();
        let reader = unix_reader::spawn_fd(read_fd, tx).expect("stdin reader");
        // Closing the writer ends the reader thread at EOF.
        // SAFETY: `write_fd` is this test's descriptor.
        unsafe { libc::close(write_fd) };
        match rx.recv_timeout(Duration::from_secs(2)) {
            Err(mpsc::RecvTimeoutError::Disconnected) => {}
            other => panic!("expected the reader to end at EOF, got {other:?}"),
        }
        // pause() runs on the loop thread: a reader that already returned
        // must release it instead of waiting for a park that never comes.
        let (done_tx, done_rx) = mpsc::channel();
        std::thread::spawn(move || {
            reader.pause();
            let _ = done_tx.send(());
        });
        assert!(
            done_rx.recv_timeout(Duration::from_secs(3)).is_ok(),
            "pause() hung after the reader exited"
        );
        // SAFETY: `read_fd` is this test's descriptor, owned by the returned
        // reader's thread now gone.
        unsafe { libc::close(read_fd) };
    }

    #[cfg(unix)]
    #[test]
    fn a_dropped_port_leaves_the_next_input_unread() {
        let (read_fd, write_fd) = input_pipe();
        let (tx, rx) = mpsc::channel();
        let reader = unix_reader::spawn_fd(read_fd, tx).expect("stdin reader");
        let port = TerminalPort {
            waker: mpsc::channel().0,
            wakes: rx,
            out: Box::new(io::sink()),
            stdin: Some(reader),
        };
        drop(port);
        // Whatever asks the next question on this terminal (`init`) must be
        // the reader of these bytes.
        pipe_write(write_fd, b"answer\n");
        std::thread::sleep(Duration::from_millis(200));
        let mut pfd = libc::pollfd {
            fd: read_fd,
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: one initialised pollfd entry, no timeout.
        let ready = unsafe { libc::poll(&mut pfd, 1, 0) };
        assert_eq!(ready, 1, "the dropped port's reader ate the next input");
        // SAFETY: both descriptors belong to this test.
        unsafe {
            libc::close(write_fd);
            libc::close(read_fd);
        }
    }

    // --- the write path ---------------------------------------------------

    struct Sink {
        bytes: Arc<Mutex<Vec<u8>>>,
        flushes: Arc<Mutex<usize>>,
    }

    impl Write for Sink {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.bytes.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            *self.flushes.lock().unwrap() += 1;
            Ok(())
        }
    }

    #[test]
    fn write_passes_the_frame_bytes_to_the_sink_and_flushes() {
        let bytes = Arc::new(Mutex::new(Vec::new()));
        let flushes = Arc::new(Mutex::new(0));
        let sink = Sink {
            bytes: bytes.clone(),
            flushes: flushes.clone(),
        };
        let (_tx, rx) = mpsc::channel();
        let mut port = TerminalPort::over(rx, Box::new(sink));
        port.write("\x1b[1;1Hhello");
        port.write("!");
        assert_eq!(
            String::from_utf8(bytes.lock().unwrap().clone()).unwrap(),
            "\x1b[1;1Hhello!"
        );
        assert_eq!(*flushes.lock().unwrap(), 2);
    }

    // --- the size rule ----------------------------------------------------

    fn size(cols: usize, rows: usize) -> TerminalSize {
        TerminalSize {
            columns: cols,
            rows,
        }
    }

    #[test]
    fn the_first_real_size_is_announced_and_the_same_size_again_is_not() {
        assert_eq!(size_change(None, Some(size(100, 40))), Some(size(100, 40)));
        assert_eq!(size_change(Some(size(100, 40)), Some(size(100, 40))), None);
    }

    #[test]
    fn any_change_of_columns_or_rows_is_announced() {
        assert_eq!(
            size_change(Some(size(100, 40)), Some(size(120, 40))),
            Some(size(120, 40))
        );
        assert_eq!(
            size_change(Some(size(100, 40)), Some(size(100, 50))),
            Some(size(100, 50))
        );
    }

    #[test]
    fn losing_the_terminal_is_not_a_resize() {
        assert_eq!(size_change(Some(size(100, 40)), None), None);
        assert_eq!(size_change(None, None), None);
    }

    #[test]
    fn a_waker_reaches_the_loops_wait() {
        let (_host, answers) = mpsc::channel();
        let mut port = TerminalPort::start(answers);
        port.waker().send(Wake::Changed).unwrap();
        assert!(matches!(port.next_wake(Some(1_000)), Some(Wake::Changed)));
    }

    #[cfg(unix)]
    #[test]
    fn the_signal_restore_puts_the_pty_termios_back() {
        let mut master: libc::c_int = -1;
        let mut slave: libc::c_int = -1;
        // SAFETY: openpty fills both descriptors; nulls mean the default
        // termios and no slave name. `null_mut` because macOS declares the
        // last two pointers `*mut` (Linux: `*const`).
        let rc = unsafe {
            libc::openpty(
                &mut master,
                &mut slave,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        assert_eq!(rc, 0, "openpty: {}", std::io::Error::last_os_error());
        // A cooked baseline, as the terminal the app is launched from has it.
        let mut base: libc::termios = unsafe { std::mem::zeroed() };
        assert_eq!(unsafe { libc::tcgetattr(slave, &mut base) }, 0);
        base.c_lflag |= libc::ECHO | libc::ICANON | libc::ISIG;
        assert_eq!(unsafe { libc::tcsetattr(slave, libc::TCSANOW, &base) }, 0);
        let mut before: libc::termios = unsafe { std::mem::zeroed() };
        assert_eq!(unsafe { libc::tcgetattr(slave, &mut before) }, 0);
        // What taking the screen does to the tty.
        let raw = raw_termios(&before);
        assert_eq!(raw.c_lflag & (libc::ECHO | libc::ICANON | libc::ISIG), 0);
        assert_eq!(unsafe { libc::tcsetattr(slave, libc::TCSANOW, &raw) }, 0);
        let mut during: libc::termios = unsafe { std::mem::zeroed() };
        assert_eq!(unsafe { libc::tcgetattr(slave, &mut during) }, 0);
        assert_eq!(during.c_lflag & libc::ECHO, 0);
        // The fatal-signal handler's restore puts the saved settings back.
        remember_signal_termios(&before);
        restore_signal_termios_on(slave);
        let mut after: libc::termios = unsafe { std::mem::zeroed() };
        assert_eq!(unsafe { libc::tcgetattr(slave, &mut after) }, 0);
        assert_eq!(
            after.c_lflag & (libc::ECHO | libc::ICANON | libc::ISIG),
            before.c_lflag & (libc::ECHO | libc::ICANON | libc::ISIG),
            "echo, line input and signals are back"
        );
        assert_eq!(
            after.c_iflag & (libc::IXON | libc::ICRNL | libc::BRKINT | libc::INPCK | libc::ISTRIP),
            before.c_iflag & (libc::IXON | libc::ICRNL | libc::BRKINT | libc::INPCK | libc::ISTRIP),
        );
        // SAFETY: both descriptors belong to this test.
        unsafe {
            libc::close(master);
            libc::close(slave);
        }
    }
}
