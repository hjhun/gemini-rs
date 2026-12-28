//! Stands between the terminal and gemini-cli. What the user types is passed on,
//! holding back an Enter that comes right after Korean or other non-ASCII text.
//!
//! An input method ends its last syllable and sends Enter in one go. gemini-cli
//! then submits what its screen last showed, without that syllable, or takes the
//! Enter for part of a paste and starts a new line.
//!
//! gemini's input goes through a terminal of its own, and so does its output
//! when its footer is to be painted over. It stays in our process group, so job
//! control reaches it as before.
use crate::process;
use crate::statusline::{Look, Overlay};
use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd};
use std::panic::{self, AssertUnwindSafe};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// Shared stall-watchdog signals between the host loop and the PTY relay.
#[derive(Debug, Default)]
pub struct Watch {
    /// Seconds the current turn has been quiet past the warning threshold (0 when not stalled).
    pub stalled: Arc<AtomicU64>,
    /// Seconds the current turn has been quietly thinking (0 when not shown).
    pub thinking_secs: Arc<AtomicU64>,
    /// Incremented on every user keystroke so active input resets the timer.
    pub keystrokes: AtomicU64,
    /// Incremented when visible non-spinner screen content changes.
    pub screen_progress: AtomicU64,
    /// Whether the current screen shows a thinking/waiting indicator.
    pub thinking: AtomicBool,
    /// Set by the host watchdog to inject Esc into gemini-cli's PTY.
    pub cancel: AtomicBool,
    /// Optional bytes queued by the host watchdog to inject into gemini-cli's PTY.
    pub inject: Mutex<Option<Vec<u8>>>,
}

/// Long enough for gemini-cli to have shown what came before the Enter.
pub const PAUSE: Duration = Duration::from_millis(80);
/// How long output is still read after gemini has ended.
const DRAIN: Duration = Duration::from_millis(500);
/// Nobody types more than this in one go; anything longer was pasted.
const TYPED: usize = 32;
const PASTE_BEGINS: &[u8] = b"\x1b[200~";
const PASTE_ENDS: &[u8] = b"\x1b[201~";

/// What has been typed, as far as the next Enter cares.
#[derive(Debug, Default)]
pub struct Keys {
    /// When the text last passed on ended in a non-ASCII character.
    wide: Option<Instant>,
    pasting: bool,
}

impl Keys {
    /// How much of `chunk` to pass on at once, and how long to wait before the
    /// rest.
    pub fn pass(&mut self, chunk: &[u8], now: Instant) -> (usize, Duration) {
        for at in 0..chunk.len() {
            if chunk[at..].starts_with(PASTE_BEGINS) {
                self.pasting = true;
            } else if chunk[at..].starts_with(PASTE_ENDS) {
                self.pasting = false;
            }
        }
        let wait = self.wait(chunk, now);
        self.wide = chunk.last().filter(|b| !b.is_ascii()).map(|_| now);
        match wait {
            Some(wait) => (chunk.len() - 1, wait),
            None => (chunk.len(), Duration::ZERO),
        }
    }

    /// How long the Enter that ends `chunk` must wait, if it must.
    fn wait(&self, chunk: &[u8], now: Instant) -> Option<Duration> {
        let before = chunk.strip_suffix(b"\r")?;
        if self.pasting || chunk.len() > TYPED || before.contains(&b'\r') {
            return None;
        }
        match before.last() {
            Some(byte) => (!byte.is_ascii()).then_some(PAUSE),
            None => PAUSE
                .checked_sub(now.duration_since(self.wide?))
                .filter(|wait| !wait.is_zero()),
        }
    }
}

fn check(result: libc::c_int) -> io::Result<()> {
    if result < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn modes(fd: libc::c_int) -> io::Result<libc::termios> {
    // SAFETY: a zeroed termios is valid to be written to.
    unsafe {
        let mut modes: libc::termios = std::mem::zeroed();
        check(libc::tcgetattr(fd, &mut modes))?;
        Ok(modes)
    }
}

fn set_modes(fd: libc::c_int, modes: &libc::termios) {
    // SAFETY: modes came from tcgetattr. A terminal that is gone needs none.
    unsafe {
        libc::tcsetattr(fd, libc::TCSADRAIN, modes);
    }
}

/// Every key as it is typed, and no signals from the terminal. Output is left
/// alone: gemini-cli writes to it directly.
fn raw(mut modes: libc::termios) -> libc::termios {
    modes.c_iflag &= !(libc::BRKINT | libc::ICRNL | libc::INPCK | libc::ISTRIP | libc::IXON);
    modes.c_cflag |= libc::CS8;
    modes.c_lflag &= !(libc::ECHO | libc::ICANON | libc::IEXTEN | libc::ISIG);
    modes.c_cc[libc::VMIN] = 1;
    modes.c_cc[libc::VTIME] = 0;
    modes
}

fn write_all(fd: libc::c_int, mut bytes: &[u8]) -> io::Result<()> {
    while !bytes.is_empty() {
        // SAFETY: the pointer and length are those of a live slice.
        let n = unsafe { libc::write(fd, bytes.as_ptr().cast(), bytes.len()) };
        if n < 0 {
            let error = io::Error::last_os_error();
            match error.kind() {
                io::ErrorKind::Interrupted => {}
                // Someone made the terminal non-blocking; wait for room.
                io::ErrorKind::WouldBlock => {
                    let mut fds = [libc::pollfd {
                        fd,
                        events: libc::POLLOUT,
                        revents: 0,
                    }];
                    // SAFETY: fds is an array of one and stays open.
                    unsafe { libc::poll(fds.as_mut_ptr(), 1, 50) };
                }
                _ => return Err(error),
            }
            continue;
        }
        bytes = &bytes[n as usize..];
    }
    Ok(())
}

/// Before gemini-cli has made its terminal raw, Ctrl-C and the like would only
/// turn into signals on a terminal that controls nobody.
fn signal_for(byte: u8, inner: &libc::termios) -> Option<libc::c_int> {
    if inner.c_lflag & libc::ISIG == 0 {
        return None;
    }
    [
        (libc::VINTR, libc::SIGINT),
        (libc::VSUSP, libc::SIGTSTP),
        (libc::VQUIT, libc::SIGQUIT),
    ]
    .into_iter()
    .find_map(|(key, signal)| (inner.c_cc[key] == byte).then_some(signal))
}

/// The rows and columns of the user's terminal.
fn terminal_size() -> Option<libc::winsize> {
    // SAFETY: a zeroed winsize is valid, and the call only writes it.
    unsafe {
        let mut size: libc::winsize = std::mem::zeroed();
        (libc::ioctl(libc::STDOUT_FILENO, libc::TIOCGWINSZ, &mut size) == 0).then_some(size)
    }
}

fn set_size(to: libc::c_int, size: &libc::winsize) {
    // SAFETY: the call only reads the size.
    unsafe {
        libc::ioctl(to, libc::TIOCSWINSZ, size);
    }
}

fn copy_size(to: libc::c_int) {
    if let Some(size) = terminal_size() {
        set_size(to, &size);
    }
}

/// Passes what gemini writes on to the terminal, with its footer painted over,
/// until told to stop and nothing more is waiting.
fn show(master: File, look: Look, stop: &AtomicBool) {
    let fd = master.as_raw_fd();
    let dimensions = |size: Option<libc::winsize>| {
        size.filter(|s| s.ws_row > 0 && s.ws_col > 0)
            .map_or((24, 80), |s| (s.ws_row, s.ws_col))
    };
    let mut known = dimensions(terminal_size());
    let mut overlay = Some(Overlay::new(known.0, known.1, look));
    let mut buffer = [0; 1 << 16];
    let mut stopping = None;
    // A terminal that is gone takes nothing, but gemini is still drained.
    let out = |bytes: &[u8]| {
        let _ = write_all(libc::STDOUT_FILENO, bytes);
    };
    loop {
        let now = dimensions(terminal_size());
        if now != known {
            known = now;
            copy_size(fd);
            if let Some(overlay) = &mut overlay {
                overlay.resize(now.0, now.1);
            }
            // gemini was told of the change before its terminal had it.
            // SAFETY: signals our own process group, which ignores it unless
            // it asks.
            unsafe { libc::kill(0, libc::SIGWINCH) };
        }
        // What something gemini left running writes is not waited for.
        if stop.load(Ordering::SeqCst)
            && stopping.get_or_insert_with(Instant::now).elapsed() > DRAIN
        {
            break;
        }
        let mut fds = [libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        }];
        // SAFETY: fds is an array of one and stays open.
        let ready = unsafe { libc::poll(fds.as_mut_ptr(), 1, 50) };
        if ready == 0 {
            if let Some(overlay) = &mut overlay {
                out(&overlay.flush());
                out(&overlay.tick());
            }
            if stopping.is_some() {
                break;
            }
            continue;
        }
        if ready < 0 {
            continue;
        }
        // SAFETY: the buffer is live and its length is given.
        let n = unsafe { libc::read(fd, buffer.as_mut_ptr().cast(), buffer.len()) };
        if n < 0 && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
            continue;
        }
        if n <= 0 {
            break;
        }
        let chunk = &buffer[..n as usize];
        let painted = overlay
            .as_mut()
            .and_then(|o| panic::catch_unwind(AssertUnwindSafe(|| o.pass(chunk))).ok());
        match painted {
            Some(bytes) => out(&bytes),
            // Without the bars rather than without a screen.
            None => {
                overlay = None;
                out(chunk);
            }
        }
    }
}

fn forward(
    master: File,
    slave: File,
    ours: libc::termios,
    echo: bool,
    stop: &AtomicBool,
    watch: Option<Arc<Watch>>,
) -> io::Result<()> {
    let (master, slave) = (master.as_raw_fd(), slave.as_raw_fd());
    let mut keys = Keys::default();
    let mut buffer = [0; 4096];
    while !stop.load(Ordering::SeqCst) {
        if let Some(w) = &watch {
            if w.cancel.swap(false, Ordering::SeqCst) {
                write_all(master, b"\x1b")?;
            }
            let queued = w
                .inject
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take();
            if let Some(bytes) = queued {
                write_all(master, &bytes)?;
            }
        }
        // The shell puts its own modes back while we are stopped.
        // SAFETY: these only ask about our terminal and process group.
        let foreground = unsafe { libc::tcgetpgrp(libc::STDIN_FILENO) == libc::getpgrp() };
        if foreground && modes(libc::STDIN_FILENO)?.c_lflag & libc::ICANON != 0 {
            set_modes(libc::STDIN_FILENO, &ours);
        }
        copy_size(master);
        let waiting = |fd| libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        // Without the echo, what comes out of the terminal is read elsewhere.
        let mut fds = [
            waiting(libc::STDIN_FILENO),
            waiting(if echo { master } else { -1 }),
        ];
        // SAFETY: fds is an array of two and both stay open.
        if unsafe { libc::poll(fds.as_mut_ptr(), 2, 50) } <= 0 {
            continue;
        }
        // What gemini's terminal echoes before gemini makes it raw.
        if fds[1].revents & libc::POLLIN != 0 {
            // SAFETY: the buffer is live and its length is given.
            let n = unsafe { libc::read(master, buffer.as_mut_ptr().cast(), buffer.len()) };
            if n > 0 {
                write_all(libc::STDOUT_FILENO, &buffer[..n as usize])?;
            }
        }
        if fds[0].revents == 0 {
            continue;
        }
        // SAFETY: as above.
        let n = unsafe { libc::read(libc::STDIN_FILENO, buffer.as_mut_ptr().cast(), buffer.len()) };
        if n <= 0 {
            break;
        }
        if let Some(watch) = &watch {
            watch.keystrokes.fetch_add(1, Ordering::Relaxed);
        }
        let chunk = &buffer[..n as usize];
        let inner = modes(slave)?;
        if let &[byte] = chunk
            && let Some(signal) = signal_for(byte, &inner)
        {
            // SAFETY: signals our own process group, as the terminal would.
            unsafe { libc::kill(0, signal) };
            continue;
        }
        let (at_once, wait) = keys.pass(chunk, Instant::now());
        write_all(master, &chunk[..at_once])?;
        if at_once < chunk.len() {
            thread::sleep(wait);
            write_all(master, &chunk[at_once..])?;
        }
    }
    Ok(())
}

/// What gemini is to have as its input and, if its footer is painted over, its
/// output and errors.
pub struct Ends {
    pub input: Stdio,
    pub output: Option<(Stdio, Stdio)>,
}

/// Stands between the user's terminal and gemini until dropped.
pub struct Relay {
    stop: Arc<AtomicBool>,
    /// The one passing typing on, then the one showing what gemini writes.
    threads: Vec<JoinHandle<()>>,
    before: libc::termios,
}

impl Relay {
    /// Returns what gemini is to use, and the relay that serves it. With
    /// `look` given, its footer is painted over.
    pub fn start(look: Option<Look>, watch: Option<Arc<Watch>>) -> io::Result<(Ends, Self)> {
        let before = modes(libc::STDIN_FILENO)?;
        let (mut master, mut slave) = (-1, -1);
        // SAFETY: openpty fills in the descriptors; the name and size are not
        // given.
        check(unsafe {
            libc::openpty(
                &mut master,
                &mut slave,
                std::ptr::null_mut(),
                &before,
                std::ptr::null(),
            )
        })?;
        // SAFETY: both were just opened and belong to nothing else.
        let (master, slave) = unsafe { (File::from_raw_fd(master), File::from_raw_fd(slave)) };
        for fd in [master.as_raw_fd(), slave.as_raw_fd()] {
            // SAFETY: only sets a flag on a descriptor we own.
            check(unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) })?;
        }
        copy_size(master.as_raw_fd());
        let copy = || slave.try_clone().map(Stdio::from);
        let input = copy()?;
        let painted = look.is_some();
        let output = match &look {
            Some(_) => Some((copy()?, copy()?)),
            None => None,
        };
        let shown = master.try_clone()?;
        process::restore_on_termination(before);
        let mut ours = raw(before);
        if painted {
            // gemini's terminal has already done to the output what ours would.
            ours.c_oflag &= !libc::OPOST;
        }
        set_modes(libc::STDIN_FILENO, &ours);
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = Arc::clone(&stop);
        let mut threads = vec![thread::spawn(move || {
            // Without a terminal to read there is nothing left to pass on.
            let _ = forward(master, slave, ours, !painted, &stopped, watch);
        })];
        if let Some(look) = look {
            let stopped = Arc::clone(&stop);
            threads.push(thread::spawn(move || show(shown, look, &stopped)));
        }
        Ok((
            Ends { input, output },
            Self {
                stop,
                threads,
                before,
            },
        ))
    }
}

impl Drop for Relay {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        for thread in self.threads.drain(..) {
            let _ = thread.join();
        }
        set_modes(libc::STDIN_FILENO, &self.before);
    }
}
