//! How gemini-cli reaches gemini-rs's tools. gemini-cli starts
//! `gemini-rs mcp-proxy <socket>` as an MCP server, which only passes lines
//! between its stdio and the socket; the tools run in gemini-rs itself, where
//! the approval policy and the user are.
use crate::ui::sanitize;
use serde_json::{Value, json};
use std::io::{self, BufRead, BufReader, Write};
use std::os::unix::fs::DirBuilderExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, channel};
use std::thread;
use std::time::Duration;

/// The name of the MCP server, so the model sees `mcp_rs_read_file`.
pub const SERVER: &str = "rs";
/// Most subagents one call may start.
pub const MAX_TASKS: usize = 4;

const LONGEST_DIRECTORY: usize = 90;

/// Runs one subagent per task.
pub type Delegate = dyn Fn(&[String]) -> Vec<io::Result<String>>;

/// A message from gemini-cli and where to answer it.
pub struct Request {
    pub message: Value,
    stream: UnixStream,
}

impl Request {
    /// Where to tell of the progress of this call, if gemini-cli asks to hear.
    pub fn progress(&self) -> Option<Progress> {
        let token = self.message["params"]["_meta"]["progressToken"].clone();
        if token.is_null() {
            return None;
        }
        Some(Progress {
            stream: self.stream.try_clone().ok()?,
            token,
            sent: 0,
        })
    }

    pub fn reply(mut self, reply: &Value) {
        // A gemini that is gone has no use for the answer.
        let _ = writeln!(self.stream, "{reply}");
    }
}

/// Lines of a running command that gemini-cli is shown, and how long each.
const SHOWN_LINES: usize = 5;
const SHOWN_WIDTH: usize = 200;

/// The progress of one call, which gemini-cli shows in the tool's box.
pub struct Progress {
    stream: UnixStream,
    token: Value,
    sent: u64,
}

impl Progress {
    pub fn report(&mut self, elapsed: Duration, output: &[u8]) {
        // It has to grow with every notification.
        self.sent = elapsed.as_secs().max(self.sent + 1);
        let note = json!({"jsonrpc": "2.0", "method": "notifications/progress",
            "params": {"progressToken": self.token, "progress": self.sent,
                       "message": latest(&String::from_utf8_lossy(output))}});
        // A gemini that is gone has no use for it.
        let _ = writeln!(self.stream, "{note}");
    }
}

/// Text without the sequences a terminal would act on.
fn plain(text: &str) -> String {
    let mut plain = String::new();
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        if c != '\u{1b}' {
            plain.push(c);
            continue;
        }
        match chars.next() {
            // Control sequences end with a letter or the like.
            Some('[') => _ = chars.find(|c| ('@'..='~').contains(c)),
            // Operating system commands end with a bell or ESC \.
            Some(']') => _ = chars.find(|c| matches!(c, '\u{7}' | '\\')),
            _ => {}
        }
    }
    plain
}

/// The last lines of the output, as a terminal would have them by now.
fn latest(output: &str) -> String {
    let lines: Vec<String> = plain(output)
        .lines()
        // A carriage return draws over the line.
        .filter_map(|line| line.trim_end_matches('\r').rsplit('\r').next())
        .filter(|line| !line.trim().is_empty())
        .map(|line| sanitize(&line.chars().take(SHOWN_WIDTH).collect::<String>()))
        .collect();
    lines[lines.len().saturating_sub(SHOWN_LINES)..].join("\n")
}

/// The socket one session's tools are served on, in a directory of its own.
pub struct Endpoint {
    directory: PathBuf,
    incoming: Receiver<Request>,
    /// Whether gemini-cli has asked which tools there are.
    pub listed: bool,
}

impl Endpoint {
    pub fn open() -> io::Result<Self> {
        static COUNT: AtomicUsize = AtomicUsize::new(0);
        let base = std::env::var_os("XDG_RUNTIME_DIR")
            .map(PathBuf::from)
            .filter(|p| p.is_dir())
            .unwrap_or_else(std::env::temp_dir);
        let number = COUNT.fetch_add(1, Ordering::Relaxed);
        let name = format!("gemini-rs-{}-{number}", std::process::id());
        let mut directory = base.join(&name);
        // A socket path has room for about 100 bytes.
        if directory.as_os_str().len() > LONGEST_DIRECTORY {
            directory = Path::new("/tmp").join(&name);
        }
        // Nobody else may reach the tools. Creating fails if the name is taken,
        // so a directory planted by someone else is never used.
        std::fs::DirBuilder::new().mode(0o700).create(&directory)?;
        let listener = UnixListener::bind(directory.join("s")).inspect_err(|_| {
            let _ = std::fs::remove_dir_all(&directory);
        })?;
        let (sender, incoming) = channel();
        thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { break };
                let sender = sender.clone();
                thread::spawn(move || {
                    let Ok(reader) = stream.try_clone() else {
                        return;
                    };
                    for line in BufReader::new(reader).lines() {
                        let Ok(line) = line else { break };
                        let Ok(message) = serde_json::from_str(&line) else {
                            continue;
                        };
                        let Ok(stream) = stream.try_clone() else {
                            break;
                        };
                        if sender.send(Request { message, stream }).is_err() {
                            break;
                        }
                    }
                });
            }
        });
        Ok(Self {
            directory,
            incoming,
            listed: false,
        })
    }

    /// Where files that belong to the session can be put.
    pub fn directory(&self) -> &Path {
        &self.directory
    }

    pub fn socket(&self) -> PathBuf {
        self.directory.join("s")
    }

    pub fn next_request(&mut self) -> Option<Request> {
        self.incoming.try_recv().ok()
    }
}

impl Drop for Endpoint {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.directory);
    }
}

/// Answers one MCP message; `None` for notifications. `call` runs a tool and
/// returns its text and whether it failed.
pub fn answer(
    message: &Value,
    tools: &[Value],
    call: impl FnOnce(&str, &Value) -> (String, bool),
) -> Option<Value> {
    if message["id"].is_null() {
        return None;
    }
    let params = &message["params"];
    let result = match message["method"].as_str() {
        Some("initialize") => Ok(json!({
            "protocolVersion": params["protocolVersion"],
            "capabilities": {"tools": {}},
            "serverInfo": {"name": "gemini-rs", "version": env!("CARGO_PKG_VERSION")},
        })),
        Some("tools/list") => Ok(json!({"tools": tools})),
        Some("tools/call") => {
            let name = params["name"].as_str().unwrap_or_default();
            let (text, failed) = call(name, &params["arguments"]);
            Ok(json!({"content": [{"type": "text", "text": text}], "isError": failed}))
        }
        Some("ping") => Ok(json!({})),
        _ => Err(json!({"code": -32601, "message": "method not found"})),
    };
    let mut reply = json!({"jsonrpc": "2.0", "id": message["id"]});
    match result {
        Ok(result) => reply["result"] = result,
        Err(error) => reply["error"] = error,
    }
    Some(reply)
}

/// The `mcp-proxy` command: stdio to the socket and back. With no socket to
/// reach, a server with no tools: a gemini started without gemini-rs. If a
/// socket was named but cannot be reached, return the error instead of
/// silently serving an empty tool list.
pub fn proxy(socket: Option<&Path>) -> io::Result<()> {
    let Some(socket) = socket else {
        let mut stdout = io::stdout().lock();
        for line in io::stdin().lock().lines() {
            let message = serde_json::from_str(&line?).unwrap_or(Value::Null);
            let none = |name: &str, _: &Value| (format!("unknown tool: {name}"), true);
            if let Some(reply) = answer(&message, &[], none) {
                writeln!(stdout, "{reply}")?;
                stdout.flush()?;
            }
        }
        return Ok(());
    };
    let stream = UnixStream::connect(socket).map_err(|error| {
        io::Error::new(
            error.kind(),
            format!("cannot reach {}: {error}", socket.display()),
        )
    })?;
    let mut to_socket = stream.try_clone()?;
    thread::spawn(move || {
        let _ = io::copy(&mut io::stdin().lock(), &mut to_socket);
        // gemini-cli closed its end: nothing more will be answered.
        let _ = to_socket.shutdown(std::net::Shutdown::Both);
    });
    let mut stdout = io::stdout().lock();
    for line in BufReader::new(stream).lines() {
        writeln!(stdout, "{}", line?)?;
        stdout.flush()?;
    }
    Ok(())
}
