//! Commands that keep running while the model goes on, such as a server.
use crate::process::Tracked;
use std::io::{self, Read};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// Most that may run at once.
const MOST: usize = 8;
/// How long to read what is left after a command has ended.
const DRAIN: Duration = Duration::from_secs(1);

#[derive(Default)]
struct Unread {
    bytes: Vec<u8>,
    dropped: bool,
}

struct Process {
    child: Child,
    /// Held while the process group may still have members.
    tracked: Option<Tracked>,
    unread: Arc<Mutex<Unread>>,
    reader: JoinHandle<()>,
    status: Option<String>,
}

impl Process {
    fn kill_group(&mut self) {
        if self.tracked.take().is_some() {
            // SAFETY: kill only takes a process group id and a signal number.
            unsafe { libc::kill(-(self.child.id() as libc::pid_t), libc::SIGKILL) };
        }
    }

    /// Notes that the command has ended, taking along whatever it started.
    fn poll(&mut self) -> io::Result<()> {
        if self.status.is_none()
            && let Some(status) = self.child.try_wait()?
        {
            self.kill_group();
            let deadline = Instant::now() + DRAIN;
            while !self.reader.is_finished() && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(10));
            }
            self.status = Some(match status.code() {
                Some(code) => format!("exit status {code}"),
                None => "stopped by a signal".into(),
            });
        }
        Ok(())
    }
}

/// The background commands of one session; they end with it.
#[derive(Default)]
pub struct Background(Vec<Process>);

impl Background {
    /// Returns the number the command is known by. Keeps the last `limit` bytes
    /// of output that have not been read yet.
    pub fn start(&mut self, command: &str, directory: &Path, limit: usize) -> io::Result<usize> {
        let mut running = 0;
        for process in &mut self.0 {
            process.poll()?;
            running += usize::from(process.status.is_none());
        }
        if running >= MOST {
            return Err(io::Error::other(format!(
                "{MOST} background commands are running; stop one first"
            )));
        }
        let mut child = Command::new("sh")
            .args(["-c", &format!("exec 2>&1\n{command}")])
            .current_dir(directory)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .process_group(0)
            .spawn()?;
        let tracked = Some(Tracked::new(child.id()));
        let mut stdout = child.stdout.take().expect("stdout was piped");
        let unread = Arc::new(Mutex::new(Unread::default()));
        let collected = Arc::clone(&unread);
        let reader = thread::spawn(move || {
            let mut buffer = [0; 4096];
            while let Ok(n @ 1..) = stdout.read(&mut buffer) {
                let mut unread = collected.lock().unwrap_or_else(PoisonError::into_inner);
                unread.bytes.extend_from_slice(&buffer[..n]);
                let excess = unread.bytes.len().saturating_sub(limit);
                unread.bytes.drain(..excess);
                unread.dropped |= excess > 0;
            }
        });
        self.0.push(Process {
            child,
            tracked,
            unread,
            reader,
            status: None,
        });
        Ok(self.0.len())
    }

    fn get(&mut self, id: u64) -> io::Result<&mut Process> {
        usize::try_from(id)
            .ok()
            .and_then(|id| self.0.get_mut(id.checked_sub(1)?))
            .ok_or_else(|| io::Error::other(format!("no background command with id {id}")))
    }

    /// Whether it still runs, and what it has written since the last call.
    pub fn output(&mut self, id: u64) -> io::Result<String> {
        let process = self.get(id)?;
        process.poll()?;
        let status = process.status.as_deref().unwrap_or("running");
        let mut unread = process
            .unread
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let taken = std::mem::take(&mut *unread);
        let note = if taken.dropped {
            "(earlier output was dropped)\n"
        } else {
            ""
        };
        let text = String::from_utf8_lossy(&taken.bytes);
        Ok(format!("{status}\n{note}{text}"))
    }

    pub fn stop(&mut self, id: u64) -> io::Result<String> {
        let process = self.get(id)?;
        process.poll()?;
        if process.status.is_none() {
            process.kill_group();
            process.child.wait()?;
            process.status = Some("stopped".into());
        }
        Ok("stopped".into())
    }
}

impl Drop for Background {
    fn drop(&mut self) {
        for process in &mut self.0 {
            process.kill_group();
            let _ = process.child.wait();
        }
    }
}
