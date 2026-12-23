use crate::client::{Client, Transport, Ui};
use crate::process::Tracked;
use std::io::{self, Read};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

/// How much of the output goes back to the agent.
const TAIL: usize = 6000;
/// How long to read what is left after the command has ended.
const DRAIN: Duration = Duration::from_secs(1);

pub struct Check {
    pub ok: bool,
    pub output: String,
}

pub struct Turn {
    pub stop: String,
    /// `None` when nothing was checked.
    pub verified: Option<bool>,
}

fn keep_tail(bytes: &mut Vec<u8>, limit: usize) {
    let excess = bytes.len().saturating_sub(limit);
    bytes.drain(..excess);
}

/// How a command ended.
pub struct Ran {
    /// `None` if a signal ended it.
    pub code: Option<i32>,
    pub output: String,
    pub interrupted: bool,
    pub timed_out: bool,
}

/// Told, about once a second, how long a command has run and what it has
/// written so far.
pub type Watch<'a> = dyn FnMut(Duration, &[u8]) + 'a;

/// How often a running command is reported.
const REPORT: Duration = Duration::from_secs(1);

/// Runs the user's own check command.
pub fn run(command: &str, workspace: &Path, interrupts: &AtomicUsize) -> io::Result<Check> {
    run_reporting(command, workspace, interrupts, &mut |_, _| {})
}

/// `run`, reporting to `watch` meanwhile.
pub fn run_reporting(
    command: &str,
    workspace: &Path,
    interrupts: &AtomicUsize,
    watch: &mut Watch,
) -> io::Result<Check> {
    let ran = run_watched(command, workspace, interrupts, TAIL, Duration::MAX, watch)?;
    let mut output = ran.output;
    if ran.interrupted {
        output.push_str("\n(interrupted)");
    }
    Ok(Check {
        ok: ran.code == Some(0) && !ran.interrupted,
        output,
    })
}

/// Runs a shell command in a process group of its own, so that an interrupt or
/// the time limit takes its children along. Keeps the last `limit` bytes.
pub fn run_limited(
    command: &str,
    workspace: &Path,
    interrupts: &AtomicUsize,
    limit: usize,
    timeout: Duration,
) -> io::Result<Ran> {
    run_watched(
        command,
        workspace,
        interrupts,
        limit,
        timeout,
        &mut |_, _| {},
    )
}

/// `run_limited`, reporting to `watch` meanwhile.
pub fn run_watched(
    command: &str,
    workspace: &Path,
    interrupts: &AtomicUsize,
    limit: usize,
    timeout: Duration,
    watch: &mut Watch,
) -> io::Result<Ran> {
    let mut child = Command::new("sh")
        .args(["-c", &format!("exec 2>&1\n{command}")])
        .current_dir(workspace)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .process_group(0)
        .spawn()?;
    let group = -(child.id() as libc::pid_t);
    let _tracked = Tracked::new(child.id());
    let mut stdout = child.stdout.take().expect("stdout was piped");
    let tail = Arc::new(Mutex::new(Vec::new()));
    let collected = Arc::clone(&tail);
    let reader = thread::spawn(move || {
        let mut buffer = [0; 4096];
        while let Ok(n @ 1..) = stdout.read(&mut buffer) {
            let mut tail = collected.lock().unwrap_or_else(PoisonError::into_inner);
            tail.extend_from_slice(&buffer[..n]);
            keep_tail(&mut tail, limit);
        }
    });
    // SAFETY: kill only takes a process group id and a signal number.
    let kill = || unsafe { libc::kill(group, libc::SIGKILL) };
    let started = Instant::now();
    let mut reported = started;
    let (mut interrupted, mut timed_out) = (false, false);
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if !interrupted && interrupts.load(Ordering::SeqCst) > 0 {
            interrupted = true;
            kill();
        }
        if !timed_out && started.elapsed() > timeout {
            timed_out = true;
            kill();
        }
        if reported.elapsed() >= REPORT {
            reported = Instant::now();
            // Not held while reporting, which writes to a socket.
            let so_far = tail.lock().unwrap_or_else(PoisonError::into_inner).clone();
            watch(started.elapsed(), &so_far);
        }
        thread::sleep(Duration::from_millis(50));
    };
    // Background children would otherwise hold the pipe open.
    kill();
    // A daemon that left the group may never close it, so do not wait for that.
    let deadline = Instant::now() + DRAIN;
    while !reader.is_finished() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(10));
    }
    let tail = tail.lock().unwrap_or_else(PoisonError::into_inner);
    Ok(Ran {
        code: status.code(),
        output: String::from_utf8_lossy(&tail).into_owned(),
        interrupted,
        timed_out,
    })
}

/// Runs a turn and, if it changed something, holds it to the check: failures go
/// back to the agent up to `retries` times.
pub fn prompt_verified<T: Transport, U: Ui>(
    client: &mut Client<T, U>,
    text: &str,
    check: Option<&mut dyn FnMut() -> io::Result<Check>>,
    retries: u32,
) -> io::Result<Turn> {
    let before = client.info.changes;
    let mut stop = client.prompt(text)?;
    let Some(check) = check else {
        return Ok(Turn {
            stop,
            verified: None,
        });
    };
    if client.info.changes == before {
        return Ok(Turn {
            stop,
            verified: None,
        });
    }
    let mut attempt = 0;
    let verified = loop {
        if stop != "end_turn" {
            break false;
        }
        client.ui.notice("verifying ...");
        let result = check()?;
        if result.ok {
            break true;
        }
        if attempt == retries || client.interrupts.load(Ordering::SeqCst) > 0 {
            client.ui.notice(&result.output);
            break false;
        }
        attempt += 1;
        client.ui.notice(&format!(
            "check failed, asking for a fix ({attempt}/{retries})"
        ));
        stop = client.prompt(&format!(
            "The verification command failed. Fix the cause; do not weaken or skip \
             the check. Its output ends with:\n\n{}",
            result.output
        ))?;
    };
    Ok(Turn {
        stop,
        verified: Some(verified),
    })
}
