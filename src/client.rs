use crate::mcp::{CHECK, DELEGATE};
use crate::permissions::{Permissions, Verdict};
use crate::policy::{Decision, FileDiff, ToolRequest, evaluate};
use serde_json::{Value, json};
use std::io;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

const STARTUP_TIMEOUT: Duration = Duration::from_secs(60);
/// How often a waiting request looks for Ctrl-C.
const POLL: Duration = Duration::from_millis(100);
const DEFAULT_MODE: &str = "default";
const NOTE_START: &str = "[gemini-rs note]";
const NOTE_END: &str = "[end of note]";
const PROMPT: &str = "session/prompt";
/// Tool kinds after which the workspace may differ.
const CHANGING: [&str; 4] = ["edit", "delete", "move", "execute"];

const QUIET: Duration = Duration::from_secs(90);
/// How often the same call may be refused or fail in one turn.
const REPEATS: u32 = 3;

/// What runs without asking. gemini-cli itself stays in `default` or `plan`, so
/// that every call still passes the policy here.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Access {
    /// Ask before every change and command.
    #[default]
    Default,
    /// Edits run; commands are asked about.
    AutoEdit,
    /// Read only.
    Plan,
    /// Whatever no rule denies runs.
    Auto,
}

impl Access {
    pub fn from_name(name: &str) -> Option<Self> {
        [Self::Default, Self::AutoEdit, Self::Plan, Self::Auto]
            .into_iter()
            .find(|a| a.name() == name)
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::AutoEdit => "auto-edit",
            Self::Plan => "plan",
            Self::Auto => "auto",
        }
    }

    /// The next step of Shift+Tab. `auto` is never a step: it has to be typed.
    pub fn next(self) -> Self {
        match self {
            Self::Default => Self::AutoEdit,
            Self::AutoEdit => Self::Plan,
            Self::Plan | Self::Auto => Self::Default,
        }
    }

    /// Whether this call runs without asking, if no rule denies it.
    fn grants(self, request: &ToolRequest) -> bool {
        match self {
            // An edit that names no file cannot have been checked.
            Self::AutoEdit => request.kind == "edit" && !request.paths.is_empty(),
            // gemini-cli asks this before reading outside the workspace.
            Self::Auto => !request.title.starts_with("Allow access to absolute path"),
            Self::Default | Self::Plan => false,
        }
    }
}

/// A stdio MCP server offered to the agent, whose `delegate` tool may run
/// without asking.
pub struct McpServer {
    pub name: String,
    pub command: String,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
}

/// Newline-delimited JSON-RPC peer.
pub trait Transport {
    fn send(&mut self, message: &Value) -> io::Result<()>;
    /// Fails with `TimedOut` if nothing arrived in time. `None` waits forever.
    fn recv(&mut self, timeout: Option<Duration>) -> io::Result<Value>;
}

pub trait Ui {
    /// A message of the user's, replayed from a resumed session.
    fn user_text(&mut self, _text: &str) {}
    fn agent_text(&mut self, text: &str);
    fn notice(&mut self, text: &str);
    /// Returns true only if the user approves this one call.
    fn approve(&mut self, request: &ToolRequest) -> bool;
}

#[derive(Debug, Default)]
pub struct Info {
    pub session: String,
    pub model: String,
    pub models: Vec<String>,
    pub commands: Vec<(String, String)>,
    /// Tokens used and the size of the context window.
    pub context: Option<(u64, u64)>,
    /// Input and output tokens of the last turn.
    pub tokens: Option<(u64, u64)>,
    /// Tool calls so far that may have changed something.
    pub changes: u32,
    /// The model the user asked for, if any.
    pub chosen_model: Option<String>,
    /// Whether the session only plans.
    pub plan: bool,
    pub access: Access,
}

static NEVER_INTERRUPTED: AtomicUsize = AtomicUsize::new(0);

pub struct Client<T, U> {
    pub transport: T,
    pub ui: U,
    pub workspace: PathBuf,
    last_id: u64,
    /// Ctrl-C presses: one cancels the turn, a second one stops waiting.
    pub interrupts: &'static AtomicUsize,
    /// Prepended to the first prompt that is not a slash command.
    pub preamble: Option<String>,
    pub info: Info,
    /// Told to the model with the next prompt: what happened to its calls or
    /// files that it could not see for itself.
    pub notes: Vec<String>,
    pub mcp: Option<McpServer>,
    pub permissions: Permissions,
    /// Silence during a turn that is worth telling the user about.
    pub quiet: Duration,
    /// The call that keeps being refused or failing, and how many times.
    stuck: (String, u32),
    /// The tool call the agent last announced and has not finished.
    running: String,
}

impl<T: Transport, U: Ui> Client<T, U> {
    pub fn new(transport: T, ui: U, workspace: PathBuf) -> Self {
        Self {
            transport,
            ui,
            workspace,
            last_id: 0,
            interrupts: &NEVER_INTERRUPTED,
            preamble: None,
            info: Info::default(),
            notes: Vec::new(),
            mcp: None,
            permissions: Permissions::default(),
            quiet: QUIET,
            stuck: (String::new(), 0),
            running: String::new(),
        }
    }

    fn mcp_servers(&self) -> Value {
        let server = self.mcp.iter().map(|server| {
            let env: Vec<Value> = server
                .env
                .iter()
                .map(|(name, value)| json!({"name": name, "value": value}))
                .collect();
            json!({"name": server.name, "command": server.command,
                   "args": server.args, "env": env})
        });
        Value::Array(server.collect())
    }

    /// Counts a call that got nowhere.
    fn stall(&mut self, title: &str) {
        if self.stuck.0 != title {
            self.stuck = (title.to_string(), 0);
        }
        self.stuck.1 += 1;
    }

    pub fn start(&mut self) -> io::Result<()> {
        self.request(
            "initialize",
            json!({"protocolVersion": 1, "clientCapabilities": {}}),
        )?;
        let session = self.request(
            "session/new",
            json!({"cwd": self.workspace, "mcpServers": self.mcp_servers()}),
        )?;
        self.info.session = session["sessionId"]
            .as_str()
            .ok_or_else(|| io::Error::other("agent returned no session id"))?
            .to_string();
        self.adopt(&session)
    }

    /// Switches to an earlier session; its history is replayed to the UI.
    pub fn resume(&mut self, id: &str) -> io::Result<()> {
        let params = json!({
            "sessionId": id,
            "cwd": self.workspace,
            "mcpServers": self.mcp_servers(),
        });
        let session = self.request("session/load", params)?;
        self.info.session = id.to_string();
        // The earlier session already carries the guidance.
        self.preamble = None;
        self.adopt(&session)
    }

    fn adopt(&mut self, session: &Value) -> io::Result<()> {
        if let Some(model) = session["models"]["currentModelId"].as_str() {
            self.info.model = model.to_string();
        }
        if let Some(models) = session["models"]["availableModels"].as_array() {
            self.info.models = models
                .iter()
                .filter_map(|m| m["modelId"].as_str().map(String::from))
                .collect();
        }
        // User settings may start the agent in a mode that skips approvals.
        // Failing to leave it is fatal, because the policy would never run.
        let mode = session["modes"]["currentModeId"].as_str();
        if mode.is_some_and(|m| m != DEFAULT_MODE) {
            self.set_mode(DEFAULT_MODE)?;
        }
        Ok(())
    }

    pub fn set_model(&mut self, model: &str) -> io::Result<()> {
        let params = json!({"sessionId": self.info.session, "modelId": model});
        self.request("session/set_model", params)?;
        self.info.model = model.to_string();
        self.info.chosen_model = Some(model.to_string());
        Ok(())
    }

    pub fn set_access(&mut self, access: Access) -> io::Result<()> {
        let plan = access == Access::Plan;
        if plan != self.info.plan {
            self.set_mode(if plan { "plan" } else { DEFAULT_MODE })?;
        }
        self.info.access = access;
        Ok(())
    }

    /// Only `default` and `plan` keep the approval policy in the loop.
    pub fn set_mode(&mut self, mode: &str) -> io::Result<()> {
        if !matches!(mode, DEFAULT_MODE | "plan") {
            return Err(io::Error::other(format!("mode {mode} skips approvals")));
        }
        let params = json!({"sessionId": self.info.session, "modeId": mode});
        self.request("session/set_mode", params)?;
        self.info.plan = mode == "plan";
        self.info.access = if self.info.plan {
            Access::Plan
        } else {
            Access::Default
        };
        Ok(())
    }

    /// Runs one turn and returns the agent's stop reason.
    pub fn prompt(&mut self, text: &str) -> io::Result<String> {
        let mut blocks = Vec::new();
        // gemini-cli joins the blocks before looking for a slash command.
        let command = text.starts_with('/');
        let notes = if command { 0 } else { self.notes.len() };
        if !command {
            if let Some(preamble) = &self.preamble {
                blocks.push(json!({"type": "text", "text": preamble}));
            }
            if notes > 0 {
                let note = format!("{NOTE_START}\n{}\n{NOTE_END}\n", self.notes.join("\n"));
                blocks.push(json!({"type": "text", "text": note}));
            }
        }
        blocks.push(json!({"type": "text", "text": text}));
        self.stuck = (String::new(), 0);
        let params = json!({"sessionId": self.info.session, "prompt": blocks});
        let result = self.request(PROMPT, params)?;
        // Only now is it certain that the model has been told.
        if !command {
            self.preamble = None;
            self.notes.drain(..notes);
        }
        let usage = &result["usage"];
        self.info.tokens = usage["inputTokens"]
            .as_u64()
            .zip(usage["outputTokens"].as_u64());
        Ok(result["stopReason"]
            .as_str()
            .unwrap_or("unknown")
            .to_string())
    }

    fn interrupted(&self) -> bool {
        self.interrupts.load(Ordering::SeqCst) > 0
    }

    /// Sends a request and serves the agent until the matching reply arrives.
    /// Everything except a turn has to be answered within a time limit.
    fn request(&mut self, method: &str, params: Value) -> io::Result<Value> {
        self.last_id += 1;
        let id = self.last_id;
        self.transport
            .send(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}))?;
        let deadline = (method != PROMPT).then(|| Instant::now() + STARTUP_TIMEOUT);
        let mut cancel_sent = false;
        let mut heard = Instant::now();
        let mut pointed_out = false;
        loop {
            let presses = self.interrupts.load(Ordering::SeqCst);
            let stuck = method == PROMPT && self.stuck.1 >= REPEATS;
            if (presses > 0 || stuck) && method == PROMPT && !cancel_sent {
                if stuck {
                    self.ui
                        .notice("stopping: the same call keeps being refused or failing");
                }
                self.transport.send(&json!({
                    "jsonrpc": "2.0",
                    "method": "session/cancel",
                    "params": {"sessionId": self.info.session},
                }))?;
                cancel_sent = true;
            } else if presses > usize::from(method == PROMPT) {
                return Err(io::Error::new(io::ErrorKind::Interrupted, "interrupted"));
            }
            let message = match self.transport.recv(Some(POLL)) {
                Ok(message) => message,
                Err(e) if e.kind() == io::ErrorKind::TimedOut => {
                    if deadline.is_some_and(|d| Instant::now() > d) {
                        return Err(io::Error::new(
                            io::ErrorKind::TimedOut,
                            format!("no reply to {method} within {STARTUP_TIMEOUT:?}"),
                        ));
                    }
                    if method == PROMPT && !pointed_out && heard.elapsed() > self.quiet {
                        pointed_out = true;
                        let running = match self.running.as_str() {
                            "" => String::new(),
                            tool => format!(" (last tool: {tool})"),
                        };
                        self.ui.notice(&format!(
                            "nothing heard for {}s{running}; Ctrl-C cancels the turn",
                            self.quiet.as_secs()
                        ));
                    }
                    continue;
                }
                Err(e) => return Err(e),
            };
            (heard, pointed_out) = (Instant::now(), false);
            match message["method"].as_str() {
                Some("session/update") => self.update(&message["params"]["update"]),
                Some("session/request_permission") => self.permission(&message)?,
                Some(_) if !message["id"].is_null() => self.transport.send(&json!({
                    "jsonrpc": "2.0",
                    "id": message["id"],
                    "error": {"code": -32601, "message": "not supported by gemini-rs"},
                }))?,
                Some(_) => {}
                None if message["id"] == id => {
                    return match message.get("error") {
                        Some(error) => Err(io::Error::other(format!("{method} failed: {error}"))),
                        None => Ok(message["result"].clone()),
                    };
                }
                None => {}
            }
        }
    }

    fn update(&mut self, update: &Value) {
        let text = update["content"]["text"].as_str();
        let changing = update["kind"]
            .as_str()
            .is_some_and(|k| CHANGING.contains(&k));
        match update["sessionUpdate"].as_str() {
            // gemini-cli announces mode changes as if the model had said it.
            Some("agent_message_chunk") => {
                if let Some(text) = text
                    && !text.starts_with("[MODE_UPDATE] ")
                {
                    self.ui.agent_text(text);
                }
            }
            // A replay also contains what gemini-cli and we put in ourselves.
            Some("user_message_chunk") => {
                if let Some(text) = text
                    && !text.starts_with("<session_context>")
                    && !text.starts_with("[Function Response:")
                {
                    let guide = self.preamble.as_deref().unwrap_or_default();
                    let mut text = text.strip_prefix(guide).unwrap_or(text);
                    if text.starts_with(NOTE_START)
                        && let Some((_, rest)) = text.split_once(NOTE_END)
                    {
                        text = rest.trim_start();
                    }
                    self.ui.user_text(text);
                }
            }
            Some("tool_call") => {
                if let Some(title) = update["title"].as_str() {
                    self.ui.notice(&format!("tool: {title}"));
                    self.running = title.to_string();
                }
            }
            Some("tool_call_update") if update["status"] == "failed" => {
                self.running.clear();
                self.ui.notice("tool failed");
                if let Some(title) = update["title"].as_str() {
                    self.stall(title);
                }
            }
            Some("tool_call_update") if update["status"] == "completed" => {
                self.running.clear();
                if changing {
                    self.info.changes += 1;
                }
            }
            Some("usage_update") => {
                self.info.context = update["used"].as_u64().zip(update["size"].as_u64());
            }
            Some("available_commands_update") => {
                let commands = update["availableCommands"].as_array();
                self.info.commands = commands
                    .into_iter()
                    .flatten()
                    .filter_map(|c| {
                        let description = c["description"].as_str().unwrap_or_default();
                        Some((c["name"].as_str()?.to_string(), description.to_string()))
                    })
                    .collect();
            }
            _ => {}
        }
    }

    fn permission(&mut self, message: &Value) -> io::Result<()> {
        let params = &message["params"];
        let request = tool_request(&params["toolCall"]);
        let cancelled = json!({"outcome": "cancelled"});
        let mcp = &params["toolCall"]["_meta"]["gemini-cli"]["mcp"];
        // Our own tools only read or run the user's check, so asking is noise.
        let ours = self.mcp.as_ref().is_some_and(|server| {
            mcp["server_name"] == server.name.as_str()
                && [DELEGATE, CHECK].iter().any(|t| mcp["tool_name"] == *t)
        });
        let outcome = if self.interrupted() {
            cancelled
        } else {
            let approved = ours || self.decide(&request);
            // Ctrl-C at the question cancels the turn rather than answering it.
            if self.interrupted() {
                cancelled
            } else {
                // Only the one-time options: an "always" answer would let later
                // calls run inside the agent without reaching this policy.
                let wanted = if approved {
                    "allow_once"
                } else {
                    "reject_once"
                };
                params["options"]
                    .as_array()
                    .and_then(|options| options.iter().find(|o| o["kind"] == wanted))
                    .map_or(
                        cancelled,
                        |o| json!({"outcome": "selected", "optionId": o["optionId"]}),
                    )
            }
        };
        self.transport.send(&json!({
            "jsonrpc": "2.0",
            "id": message["id"],
            "result": {"outcome": outcome},
        }))
    }

    fn decide(&mut self, request: &ToolRequest) -> bool {
        let denied = match evaluate(request, &self.workspace) {
            Decision::Deny(reason) => Some(reason),
            Decision::Ask => None,
        };
        let ruled = self.permissions.judge(request, &self.workspace);
        let denied = denied.or_else(|| match &ruled {
            Some(Verdict::Deny(reason)) => Some(reason.clone()),
            _ => None,
        });
        if let Some(reason) = denied {
            self.notes.push(format!(
                "Refused by policy ({reason}), not by the user: {}",
                request.title
            ));
            self.ui
                .notice(&format!("blocked ({reason}): {}", request.title));
            self.stall(&request.title);
            return false;
        }
        let approved = match ruled {
            Some(Verdict::Allow(pattern)) => {
                self.ui.notice(&format!(
                    "allowed by your rule {pattern:?}: {}",
                    request.title
                ));
                true
            }
            _ if self.info.access.grants(request) => {
                let mode = self.info.access.name();
                self.ui
                    .notice(&format!("approved by {mode} mode: {}", request.title));
                true
            }
            _ => self.ui.approve(request),
        };
        if approved {
            self.stuck = (String::new(), 0);
        } else {
            self.stall(&request.title);
        }
        if approved && CHANGING.contains(&request.kind.as_str()) {
            self.info.changes += 1;
        }
        approved
    }
}

fn tool_request(call: &Value) -> ToolRequest {
    let items = |key: &str| call[key].as_array().into_iter().flatten();
    let text = |value: &Value| value.as_str().unwrap_or_default().to_string();
    let mut paths: Vec<PathBuf> = items("content")
        .chain(items("locations"))
        .filter_map(|item| item["path"].as_str())
        .map(PathBuf::from)
        .collect();
    paths.sort();
    paths.dedup();
    ToolRequest {
        detail: items("content")
            .filter(|item| item["type"] == "content")
            .filter_map(|item| item["content"]["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n"),
        kind: call["kind"].as_str().unwrap_or("other").to_string(),
        title: text(&call["title"]),
        paths,
        diffs: items("content")
            .filter(|item| item["type"] == "diff")
            .map(|item| FileDiff {
                path: text(&item["path"]).into(),
                old: text(&item["oldText"]),
                new: text(&item["newText"]),
            })
            .collect(),
    }
}
