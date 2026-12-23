use crate::client::Transport;
use serde_json::Value;
use std::io::{self, BufRead, BufReader, Write};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::Once;
use std::sync::atomic::{AtomicI32, AtomicUsize, Ordering};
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

extern "C" fn take_agents_along(signal: libc::c_int) {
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
        let mut child = Command::new(program)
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
            .process_group(0)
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
