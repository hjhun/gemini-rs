use crate::client::Transport;
use serde_json::Value;
use std::fs::File;
use std::io::{self, BufRead, BufReader, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::Once;
use std::sync::atomic::{AtomicI32, AtomicPtr, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
use std::thread;
use std::time::{Duration, Instant};

/// Ctrl-C presses since the current action began.
pub static INTERRUPTS: AtomicUsize = AtomicUsize::new(0);

extern "C" fn count_interrupt(_signal: libc::c_int) {
    INTERRUPTS.fetch_add(1, Ordering::SeqCst);
}

/// Turns Ctrl-C into a request to cancel instead of ending the program.
pub fn catch_interrupts() {
    // SAFETY: the handler only performs an atomic add, which is signal safe,
    // and the zeroed action is a valid starting value.
    unsafe {
        let mut action: libc::sigaction = std::mem::zeroed();
        action.sa_sigaction = count_interrupt as extern "C" fn(libc::c_int) as usize;
        action.sa_flags = libc::SA_RESTART;
        libc::sigaction(libc::SIGINT, &action, std::ptr::null_mut());
    }
}

/// Process groups of the running agents, 0 for a free slot. Read from a signal
/// handler, so it is a plain array of atomics.
static GROUPS: [AtomicI32; 32] = [const { AtomicI32::new(0) }; 32];
/// How long an agent gets to stop by itself.
const GRACE: Duration = Duration::from_millis(500);

fn signal_group(group: i32, signal: libc::c_int) {
    // SAFETY: kill only takes a process group id and a signal number.
    unsafe {
        libc::kill(-group, signal);
    }
}

/// The terminal's modes from before we changed them, to be put back however we
/// end. Set once and never freed, as a signal handler reads it.
static TERMINAL: AtomicPtr<libc::termios> = AtomicPtr::new(std::ptr::null_mut());

pub(crate) fn restore_on_termination(modes: libc::termios) {
    TERMINAL.store(Box::into_raw(Box::new(modes)), Ordering::SeqCst);
    pass_on_termination();
}

extern "C" fn take_agents_along(signal: libc::c_int) {
    let modes = TERMINAL.load(Ordering::SeqCst);
    if !modes.is_null() {
        // SAFETY: what was stored is never freed, and tcsetattr is signal safe.
        unsafe { libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, modes) };
    }
    for group in &GROUPS {
        let group = group.load(Ordering::SeqCst);
        if group > 0 {
            signal_group(group, libc::SIGTERM);
        }
    }
    // SAFETY: both calls are signal safe; the signal is delivered again, now
    // with its usual effect, once this handler returns.
    unsafe {
        libc::signal(signal, libc::SIG_DFL);
        libc::raise(signal);
    }
}

/// Agents have process groups of their own, so whatever ends gemini-rs has to
/// be passed on to them.
fn pass_on_termination() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        for signal in [libc::SIGHUP, libc::SIGTERM, libc::SIGQUIT] {
            // SAFETY: the handler only uses signal safe calls, and the zeroed
            // structures are valid to be written to.
            unsafe {
                let mut old: libc::sigaction = std::mem::zeroed();
                libc::sigaction(signal, std::ptr::null(), &mut old);
                // Under nohup, for one, the signal is meant to be ignored.
                if old.sa_sigaction == libc::SIG_IGN {
                    continue;
                }
                let mut action: libc::sigaction = std::mem::zeroed();
                action.sa_sigaction = take_agents_along as extern "C" fn(libc::c_int) as usize;
                libc::sigaction(signal, &action, std::ptr::null_mut());
            }
        }
    });
}

/// Whatever might stop to ask something is told not to: nobody can answer.
const UNATTENDED: [(&str, &str); 6] = [
    ("GIT_TERMINAL_PROMPT", "0"),
    ("GIT_EDITOR", ":"),
    ("GIT_PAGER", "cat"),
    ("PAGER", "cat"),
    ("DEBIAN_FRONTEND", "noninteractive"),
    ("SSH_ASKPASS_REQUIRE", "never"),
];

/// A shell command as gemini-rs runs it: with both streams on one pipe, and in a
/// session of its own. It so has no terminal, where reading would stop it for
/// good, and its process group is its pid.
pub(crate) fn shell(command: &str, directory: &Path) -> Command {
    let mut shell = crate::sandbox::shell(directory);
    shell
        .args(["-c", &format!("exec 2>&1\n{command}")])
        .current_dir(directory)
        .envs(UNATTENDED)
        .stdin(Stdio::null())
        .stdout(Stdio::piped());
    // SAFETY: between fork and exec only an async signal safe call is made.
    unsafe {
        shell.pre_exec(|| {
            if libc::setsid() < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    shell
}

/// A shell command attached to a PTY of its own, for yolo mode where safe
/// confirmation prompts are answered automatically. Echo and ONLCR are off so
/// output keeps Unix line endings and auto-answers are not echoed back.
pub(crate) fn shell_pty(command: &str, directory: &Path) -> io::Result<(Command, File)> {
    let (mut master, mut slave) = (-1, -1);
    // SAFETY: openpty fills in the descriptors; name, termios and winsize are omitted.
    if unsafe {
        libc::openpty(
            &mut master,
            &mut slave,
            std::ptr::null_mut(),
            std::ptr::null(),
            std::ptr::null(),
        )
    } < 0
    {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: both descriptors were just created by openpty and belong to nothing else.
    let (master, slave) = unsafe { (File::from_raw_fd(master), File::from_raw_fd(slave)) };
    // Prevent the child from inheriting master so EIO arrives when the child exits.
    // SAFETY: only sets FD_CLOEXEC on a descriptor we own.
    if unsafe { libc::fcntl(master.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: zeroed termios is valid for tcgetattr/tcsetattr on our slave fd.
    unsafe {
        let mut modes: libc::termios = std::mem::zeroed();
        if libc::tcgetattr(slave.as_raw_fd(), &mut modes) == 0 {
            modes.c_lflag &= !libc::ECHO;
            modes.c_oflag &= !libc::ONLCR;
            libc::tcsetattr(slave.as_raw_fd(), libc::TCSANOW, &modes);
        }
    }
    let stdin = Stdio::from(slave.try_clone()?);
    let stdout = Stdio::from(slave.try_clone()?);
    let stderr = Stdio::from(slave);
    let mut shell = crate::sandbox::shell(directory);
    shell
        .args(["-c", command])
        .current_dir(directory)
        .envs(UNATTENDED)
        .stdin(stdin)
        .stdout(stdout)
        .stderr(stderr);
    // SAFETY: between fork and exec only async-signal-safe calls are made.
    unsafe {
        shell.pre_exec(|| {
            if libc::setsid() < 0 {
                return Err(io::Error::last_os_error());
            }
            let _ = libc::ioctl(libc::STDIN_FILENO, libc::TIOCSCTTY as _, 0);
            Ok(())
        });
    }
    Ok((shell, master))
}

/// The length of `bytes` without a character still unfinished at its end.
pub(crate) fn complete(bytes: &[u8]) -> usize {
    for back in 1..=bytes.len().min(3) {
        let byte = bytes[bytes.len() - back];
        if byte & 0xc0 != 0x80 {
            let needed = match byte {
                0xc0..=0xdf => 2,
                0xe0..=0xef => 3,
                0xf0..=0xf7 => 4,
                _ => 1,
            };
            return bytes.len() - if needed > back { back } else { 0 };
        }
    }
    bytes.len()
}

/// Command output as text. If its front was cut off, that may have been in the
/// middle of a character.
pub(crate) fn text(bytes: &[u8], cut: bool) -> String {
    let skip = if cut {
        bytes
            .iter()
            .take(3)
            .take_while(|b| *b & 0xc0 == 0x80)
            .count()
    } else {
        0
    };
    String::from_utf8_lossy(&bytes[skip..]).into_owned()
}

/// Keeps a process group on the list of those to stop with gemini-rs.
pub(crate) struct Tracked(Option<usize>);

impl Tracked {
    pub(crate) fn new(group: u32) -> Self {
        pass_on_termination();
        let group = group as i32;
        Self(GROUPS.iter().position(|free| {
            free.compare_exchange(0, group, Ordering::SeqCst, Ordering::SeqCst)
                .is_ok()
        }))
    }
}

impl Drop for Tracked {
    fn drop(&mut self) {
        if let Some(slot) = self.0 {
            GROUPS[slot].store(0, Ordering::SeqCst);
        }
    }
}

/// Tells gemini-cli to skip the native OS keyring and use file storage.
pub const FORCE_FILE_STORAGE: &str = "GEMINI_FORCE_FILE_STORAGE";

/// Whether gemini-cli should be told to use file storage instead of the OS
/// keyring. Over SSH (no DISPLAY / WAYLAND_DISPLAY) with a locked GNOME
/// keyring, keytar's libsecret probe blocks a libuv worker thread forever so
/// Node hangs on exit. Respects an explicit `GEMINI_FORCE_FILE_STORAGE` value
/// and preserves graphical sessions or manually unlocked keyrings.
pub fn needs_file_storage() -> bool {
    needs_file_storage_with(
        std::env::var_os(FORCE_FILE_STORAGE).is_some(),
        has_display(),
        keyring_is_unlocked,
    )
}

fn has_display() -> bool {
    ["DISPLAY", "WAYLAND_DISPLAY"]
        .into_iter()
        .any(|var| std::env::var_os(var).is_some_and(|v| !v.is_empty()))
}

fn needs_file_storage_with(
    already_set: bool,
    graphical: bool,
    unlocked: impl FnOnce() -> Option<bool>,
) -> bool {
    if already_set || graphical {
        return false;
    }
    !matches!(unlocked(), Some(true))
}

/// Parses `busctl get-property ... Locked` (`b true`/`b false`) or `gdbus`
/// (`(<true>,)`/`(<false>,)`) output into whether the collection is locked.
fn parse_locked_output(text: &str) -> Option<bool> {
    let trimmed = text.trim();
    if trimmed == "b false" || trimmed == "(<false>,)" {
        Some(false)
    } else if trimmed == "b true" || trimmed == "(<true>,)" {
        Some(true)
    } else {
        None
    }
}

/// Queries Secret Service over D-Bus with a short timeout; returns `Some(true)`
/// only when the default/login collection is confirmed unlocked.
fn keyring_is_unlocked() -> Option<bool> {
    let has_bus = std::env::var_os("DBUS_SESSION_BUS_ADDRESS").is_some_and(|v| !v.is_empty());
    if !has_bus {
        return None;
    }
    let paths = [
        "/org/freedesktop/secrets/aliases/default",
        "/org/freedesktop/secrets/collection/login",
    ];
    for path in paths {
        if let Some(locked) = query_dbus_locked(
            "busctl",
            &[
                "--user",
                "--timeout=300ms",
                "get-property",
                "org.freedesktop.secrets",
                path,
                "org.freedesktop.Secret.Collection",
                "Locked",
            ],
        ) {
            return Some(!locked);
        }
        if let Some(locked) = query_dbus_locked(
            "gdbus",
            &[
                "call",
                "--session",
                "--timeout",
                "1",
                "--dest",
                "org.freedesktop.secrets",
                "--object-path",
                path,
                "--method",
                "org.freedesktop.DBus.Properties.Get",
                "org.freedesktop.Secret.Collection",
                "Locked",
            ],
        ) {
            return Some(!locked);
        }
    }
    None
}

fn query_dbus_locked(program: &str, args: &[&str]) -> Option<bool> {
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let deadline = Instant::now() + Duration::from_millis(350);
    loop {
        match child.try_wait().ok()? {
            Some(status) => {
                if !status.success() {
                    return None;
                }
                let out = child.wait_with_output().ok()?;
                return parse_locked_output(&String::from_utf8_lossy(&out.stdout));
            }
            None if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
            None => thread::sleep(Duration::from_millis(10)),
        }
    }
}

/// An agent running as a child process, spoken to over its stdio. It has its
/// own process group so that Ctrl-C reaches only gemini-rs.
pub struct AgentProcess {
    child: Child,
    stdin: ChildStdin,
    messages: Receiver<Value>,
    _tracked: Tracked,
}

impl AgentProcess {
    pub fn spawn(program: &str, workspace: &Path, verbose: bool) -> io::Result<Self> {
        Self::spawn_with(program, workspace, verbose, &[], &[])
    }

    pub fn spawn_with(
        program: &str,
        workspace: &Path,
        verbose: bool,
        args: &[String],
        env: &[(String, String)],
    ) -> io::Result<Self> {
        let mut command = Command::new(program);
        command
            .arg("--acp")
            .args(args)
            .envs(env.iter().map(|(name, value)| (name, value)))
            .current_dir(workspace)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(if verbose {
                Stdio::inherit()
            } else {
                Stdio::null()
            })
            .process_group(0);
        if needs_file_storage() && !env.iter().any(|(name, _)| name == FORCE_FILE_STORAGE) {
            command.env(FORCE_FILE_STORAGE, "true");
        }
        let mut child = command
            .spawn()
            .map_err(|e| io::Error::new(e.kind(), format!("cannot run {program}: {e}")))?;
        let tracked = Tracked::new(child.id());
        let stdin = child.stdin.take().expect("stdin was piped");
        let stdout = child.stdout.take().expect("stdout was piped");
        let (sender, messages) = channel();
        thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                // Anything that is not JSON is stray logging from the agent.
                if let Ok(message) = serde_json::from_str(&line)
                    && sender.send(message).is_err()
                {
                    break;
                }
            }
        });
        Ok(Self {
            child,
            stdin,
            messages,
            _tracked: tracked,
        })
    }
}

fn closed() -> io::Error {
    io::Error::new(
        io::ErrorKind::UnexpectedEof,
        "agent closed the connection (run with --verbose to see why)",
    )
}

impl Transport for AgentProcess {
    fn send(&mut self, message: &Value) -> io::Result<()> {
        writeln!(self.stdin, "{message}")
            .and_then(|()| self.stdin.flush())
            .map_err(|_| closed())
    }

    fn recv(&mut self, timeout: Option<Duration>) -> io::Result<Value> {
        match timeout {
            None => self.messages.recv().map_err(|_| closed()),
            Some(limit) => self.messages.recv_timeout(limit).map_err(|e| match e {
                RecvTimeoutError::Disconnected => closed(),
                RecvTimeoutError::Timeout => io::ErrorKind::TimedOut.into(),
            }),
        }
    }
}

impl Drop for AgentProcess {
    fn drop(&mut self) {
        let group = self.child.id() as i32;
        // Its own helpers, such as our MCP server, need the chance to stop too.
        signal_group(group, libc::SIGTERM);
        let deadline = Instant::now() + GRACE;
        while matches!(self.child.try_wait(), Ok(None)) && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        // Whatever is left of the group goes now.
        signal_group(group, libc::SIGKILL);
        let _ = self.child.wait();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn needs_file_storage_respects_override_display_and_unlocked_keyring() {
        assert!(!needs_file_storage_with(true, false, || Some(false)));
        assert!(!needs_file_storage_with(false, true, || Some(false)));
        assert!(!needs_file_storage_with(false, false, || Some(true)));
        assert!(needs_file_storage_with(false, false, || Some(false)));
        assert!(needs_file_storage_with(false, false, || None));
    }

    #[test]
    fn parses_busctl_and_gdbus_locked_property_outputs() {
        assert_eq!(parse_locked_output("b false\n"), Some(false));
        assert_eq!(parse_locked_output("b true\n"), Some(true));
        assert_eq!(parse_locked_output("(<false>,)\n"), Some(false));
        assert_eq!(parse_locked_output("(<true>,)\n"), Some(true));
        assert_eq!(parse_locked_output("error"), None);
    }
}
