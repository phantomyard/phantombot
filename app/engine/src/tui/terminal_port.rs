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
//!   what Node's `setRawMode(true)` applies — and on Windows it is the console
//!   mode pair plus virtual-terminal processing for the frame's ANSI.
//!
//! Deliberately no signal ownership and no screen brackets: the boot bracket
//! (`super::boot`) and the prompt borrow (`super::stdin`) decide those, and
//! the loop only ever `write`s frame bytes through here.
//!
//! [`EngineHost`]: super::engine_host::EngineHost

use std::io::{self, Read, Write};
use std::sync::mpsc::{self, Receiver, Sender};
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
}

// ---------------------------------------------------------------------------
// The port
// ---------------------------------------------------------------------------

/// The real terminal end of the loop.
pub struct TerminalPort {
    wakes: Receiver<Wake>,
    out: Box<dyn Write + Send>,
}

impl TerminalPort {
    /// Mount the port over the real stdin and stdout: `answers` is the
    /// receiving end [`EngineHost::new`](super::engine_host::EngineHost::new)
    /// returns. Spawns the stdin reader, the answer pump and the resize
    /// watcher — a thread that cannot be spawned is skipped, never fatal (the
    /// loop still ticks on its deadlines).
    pub fn start(answers: Receiver<HostAnswer>) -> Self {
        let (tx, rx) = mpsc::channel();
        spawn_stdin_reader(tx.clone());
        spawn_answer_pump(answers, tx.clone());
        spawn_resize_watcher(tx);
        TerminalPort {
            wakes: rx,
            out: Box::new(io::stdout()),
        }
    }

    /// The port over an injected wake channel and sink (tests).
    pub fn over(wakes: Receiver<Wake>, out: Box<dyn Write + Send>) -> Self {
        TerminalPort { wakes, out }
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

/// Read stdin on its own thread and send each decoded chunk as
/// [`Wake::Input`]: the `data` listener Node attaches in the TUI.
fn spawn_stdin_reader(tx: Sender<Wake>) {
    let spawned = std::thread::Builder::new()
        .name("tui-stdin".to_string())
        .spawn(move || {
            let mut stdin = io::stdin();
            let mut queue = Utf8Queue::new();
            let mut buf = [0u8; READ_CHUNK];
            loop {
                match stdin.read(&mut buf) {
                    // EOF, or a read error: the terminal is gone.
                    Ok(0) | Err(_) => return,
                    Ok(n) => {
                        if let Some(chunk) = queue.push(&buf[..n]) {
                            if tx.send(Wake::Input(chunk)).is_err() {
                                return;
                            }
                        }
                    }
                }
            }
        });
    drop(spawned);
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
    use std::io;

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
    /// a byte like every other key), no input or output translation.
    pub fn enter_raw_mode() -> io::Result<RawMode> {
        let mut saved: libc::termios = unsafe { std::mem::zeroed() };
        // SAFETY: tcgetattr fills `saved` for the stdin fd.
        if unsafe { libc::tcgetattr(libc::STDIN_FILENO, &mut saved) } != 0 {
            return Err(io::Error::last_os_error());
        }
        let mut raw = saved;
        raw.c_lflag &= !(libc::ICANON | libc::ECHO | libc::ISIG | libc::IEXTEN);
        raw.c_iflag &= !(libc::IXON | libc::ICRNL | libc::BRKINT | libc::INPCK | libc::ISTRIP);
        raw.c_oflag &= !libc::OPOST;
        raw.c_cflag |= libc::CS8;
        raw.c_cc[libc::VMIN] = 1;
        raw.c_cc[libc::VTIME] = 0;
        // SAFETY: `raw` is a valid termios for the stdin fd.
        if unsafe { libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &raw) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(RawMode { saved })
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
            return Err(io::Error::last_os_error());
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
}

pub use tty::{enter_raw_mode, RawMode};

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
    fn a_truncated_multibyte_sequence_at_eof_stays_pending_rather_than_vanishing() {
        let mut q = Utf8Queue::new();
        assert_eq!(q.push(&[0xE2, 0x82]), None);
        assert_eq!(q.pending_len(), 2);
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
}
