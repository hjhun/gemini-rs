//! Passes what the user types on to gemini-cli, holding back an Enter that
//! comes right after Korean or other non-ASCII text.
//!
//! An input method ends its last syllable and sends Enter in one go. gemini-cli
//! then submits what its screen last showed, without that syllable, or takes the
//! Enter for part of a paste and starts a new line.
//!
//! Only gemini's input goes through here, on a terminal of its own. Its output
//! goes to the user's terminal as before, and it stays in our process group, so
//! resizing and job control reach it as before.
use crate::process;
use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// Long enough for gemini-cli to have shown what came before the Enter.
pub const PAUSE: Duration = Duration::from_millis(80);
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
            if error.kind() != io::ErrorKind::Interrupted {
                return Err(error);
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

fn copy_size(to: libc::c_int) {
    // SAFETY: a zeroed winsize is valid, and both calls only read or write it.
    unsafe {
        let mut size: libc::winsize = std::mem::zeroed();
        if libc::ioctl(libc::STDOUT_FILENO, libc::TIOCGWINSZ, &mut size) == 0 {
            libc::ioctl(to, libc::TIOCSWINSZ, &size);
        }
    }
}

fn forward(master: File, slave: File, ours: libc::termios, stop: &AtomicBool) -> io::Result<()> {
    let (master, slave) = (master.as_raw_fd(), slave.as_raw_fd());
    let mut keys = Keys::default();
    let mut buffer = [0; 4096];
    while !stop.load(Ordering::SeqCst) {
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
        let mut fds = [waiting(libc::STDIN_FILENO), waiting(master)];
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

/// Stands between the user's terminal and gemini's input until dropped.
pub struct Relay {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    before: libc::termios,
}

impl Relay {
    /// Returns what gemini is to read from, and the relay that feeds it.
    pub fn start() -> io::Result<(Stdio, Self)> {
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
        let input = Stdio::from(slave.try_clone()?);
        process::restore_on_termination(before);
        let ours = raw(before);
        set_modes(libc::STDIN_FILENO, &ours);
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = Arc::clone(&stop);
        let thread = thread::spawn(move || {
            // Without a terminal to read there is nothing left to pass on.
            let _ = forward(master, slave, ours, &stopped);
        });
        Ok((
            input,
            Self {
                stop,
                thread: Some(thread),
                before,
            },
        ))
    }
}

impl Drop for Relay {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        set_modes(libc::STDIN_FILENO, &self.before);
    }
}
