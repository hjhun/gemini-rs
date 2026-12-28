use crate::autoprompt::{self, Action};
use crate::client::{Client, Transport, Ui};
use crate::process::{self, Tracked};
use std::fs::File;
use std::io::{self, Read, Write};
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

/// How much of the output goes back to the agent.
const TAIL: usize = 6000;
/// How long to read what is left after the command has ended.
const DRAIN: Duration = Duration::from_secs(1);
/// Longest the user's check may take.
pub const CHECK_TIME: Duration = Duration::from_secs(30 * 60);

pub struct Check {
    pub ok: bool,
    pub output: String,
}

pub struct Turn {
    pub stop: String,
    /// `None` when nothing was checked.
    pub verified: Option<bool>,
}

/// The end of what a command has written.
struct Tail {
    bytes: Vec<u8>,
    cut: bool,
    last: Instant,
    /// Total bytes ever read from the command.
    total: usize,
    /// Recent bytes accumulated since the last auto-answer.
    pending: Vec<u8>,
}

/// How a command ended.
pub struct Ran {
    /// `None` if a signal ended it.
    pub code: Option<i32>,
    pub output: String,
    pub interrupted: bool,
    pub timed_out: bool,
    /// Stopped because the command prompted for a password or secret.
    pub blocked_secret: bool,
    /// How many confirmation prompts were automatically answered.
    pub auto_answered: usize,
    /// How long it had written nothing when it ended.
    pub quiet: Duration,
}

/// Told, about once a second, how long a command has run and what it has
/// written so far.
pub type Watch<'a> = dyn FnMut(Duration, &[u8]) + 'a;

/// How often a running command is reported.
const REPORT: Duration = Duration::from_secs(1);
/// Silence before inspecting output for an interactive confirmation prompt.
const QUIET_BEFORE_ANSWER: Duration = Duration::from_millis(200);
/// Cap on automatic replies in a single command invocation.
const MAX_AUTO_ANSWERS: usize = 20;
/// Cap on answering the exact same prompt line repeatedly.
const MAX_SAME_PROMPT: usize = 3;
/// Cap on buffered bytes inspected for prompt detection.
const PENDING_LIMIT: usize = 4096;

/// Runs the user's own check command.
pub fn run(command: &str, workspace: &Path, interrupts: &AtomicUsize) -> io::Result<Check> {
    run_reporting(command, workspace, interrupts, CHECK_TIME, &mut |_, _| {})
}

/// `run`, reporting to `watch` meanwhile.
pub fn run_reporting(
    command: &str,
    workspace: &Path,
    interrupts: &AtomicUsize,
    limit: Duration,
    watch: &mut Watch,
) -> io::Result<Check> {
    let ran = run_watched(command, workspace, interrupts, TAIL, limit, watch)?;
    let mut output = ran.output;
    if ran.interrupted {
        output.push_str("\n(interrupted)");
    }
    if ran.timed_out {
        output.push_str(&format!("\n(stopped after {}s)", limit.as_secs()));
    }
    Ok(Check {
        ok: ran.code == Some(0) && !ran.interrupted && !ran.timed_out,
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
    run_watched_with(command, workspace, interrupts, limit, timeout, false, watch)
}

/// `run_watched`, optionally running under a PTY that automatically answers
/// safe confirmation prompts and stops on password/secret prompts.
pub fn run_watched_with(
    command: &str,
    workspace: &Path,
    interrupts: &AtomicUsize,
    limit: usize,
    timeout: Duration,
    auto_confirm: bool,
    watch: &mut Watch,
) -> io::Result<Ran> {
    let (mut child, mut stream, mut writer): (_, Box<dyn Read + Send>, Option<File>) =
        if auto_confirm {
            let (mut cmd, master) = process::shell_pty(command, workspace)?;
            let writer = master.try_clone()?;
            let child = cmd.spawn()?;
            (child, Box::new(master), Some(writer))
        } else {
            let mut child = process::shell(command, workspace).spawn()?;
            let stdout = child.stdout.take().expect("stdout was piped");
            (child, Box::new(stdout), None)
        };
    let group = -(child.id() as libc::pid_t);
    let _tracked = Tracked::new(child.id());
    let tail = Arc::new(Mutex::new(Tail {
        bytes: Vec::new(),
        cut: false,
        last: Instant::now(),
        total: 0,
        pending: Vec::new(),
    }));
    let collected = Arc::clone(&tail);
    let reader = thread::spawn(move || {
        let mut buffer = [0; 4096];
        while let Ok(n @ 1..) = stream.read(&mut buffer) {
            let mut tail = collected.lock().unwrap_or_else(PoisonError::into_inner);
            tail.bytes.extend_from_slice(&buffer[..n]);
            let excess = tail.bytes.len().saturating_sub(limit);
            tail.bytes.drain(..excess);
            tail.cut |= excess > 0;
            tail.total = tail.total.saturating_add(n);
            tail.pending.extend_from_slice(&buffer[..n]);
            let pending_excess = tail.pending.len().saturating_sub(PENDING_LIMIT);
            tail.pending.drain(..pending_excess);
            tail.last = Instant::now();
        }
    });
    // SAFETY: kill only takes a process group id and a signal number.
    let kill = || unsafe { libc::kill(group, libc::SIGKILL) };
    let started = Instant::now();
    let mut reported = started;
    let (mut interrupted, mut timed_out, mut blocked_secret) = (false, false, false);
    let (mut auto_answered, mut answered_at, mut same_prompt) = (0usize, 0usize, 0usize);
    let mut last_prompt = String::new();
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
        if !interrupted
            && !timed_out
            && !blocked_secret
            && let Some(pty) = writer.as_mut()
        {
            let candidate = {
                let tail = tail.lock().unwrap_or_else(PoisonError::into_inner);
                if tail.total > answered_at && tail.last.elapsed() >= QUIET_BEFORE_ANSWER {
                    Some((
                        tail.total,
                        String::from_utf8_lossy(&tail.pending).into_owned(),
                    ))
                } else {
                    None
                }
            };
            if let Some((total, text)) = candidate {
                match autoprompt::classify(&text) {
                    Some(Action::BlockSecret) => {
                        blocked_secret = true;
                        kill();
                    }
                    Some(Action::Reply(reply)) => {
                        let line = autoprompt::last_line(&text).unwrap_or_default();
                        if line == last_prompt {
                            same_prompt += 1;
                        } else {
                            last_prompt = line;
                            same_prompt = 1;
                        }
                        if auto_answered < MAX_AUTO_ANSWERS && same_prompt <= MAX_SAME_PROMPT {
                            let _ = pty.write_all(reply.as_bytes()).and_then(|()| pty.flush());
                            auto_answered += 1;
                            let mut tail = tail.lock().unwrap_or_else(PoisonError::into_inner);
                            if tail.total == total {
                                tail.pending.clear();
                            }
                        }
                        answered_at = total;
                    }
                    None => {
                        answered_at = total;
                    }
                }
            }
        }
        if reported.elapsed() >= REPORT {
            reported = Instant::now();
            // Not held while reporting, which writes to a socket.
            let so_far = tail
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .bytes
                .clone();
            watch(started.elapsed(), &so_far[..process::complete(&so_far)]);
        }
        thread::sleep(Duration::from_millis(50));
    };
    drop(writer);
    let quiet = tail
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .last
        .elapsed();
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
        output: process::text(&tail.bytes, tail.cut),
        interrupted,
        timed_out,
        blocked_secret,
        auto_answered,
        quiet,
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
    client.ledger.asked(text);
    let mut stop = client.prompt(text)?;
    if check.is_none()
        && stop == "end_turn"
        && client.interrupts.load(Ordering::SeqCst) == 0
        && let Some(reason) = client.send_back()
    {
        client
            .ui
            .notice("asking it to build or test the change ...");
        stop = client.prompt(&reason)?;
    }
    client.turn.reset_gate();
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
