use crate::background::Background;
use crate::guard::Seen;
use crate::ledger::{Ledger, only_looks};
use crate::mcp::{self, Delegate, Endpoint, MAX_TASKS, Progress, SERVER};
use crate::permissions::{Permissions, Verdict};
use crate::policy::{Decision, FileDiff, ToolRequest, evaluate, is_protected, relative};
use crate::relay::Watch;
use crate::review;
use crate::snapshot::{self, Snapshot};
use crate::tools::Job;
use crate::turns::{self, Change, Journal};
use crate::{rules, tools, verify};
use serde_json::{Value, json};
use std::collections::HashSet;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Child, ExitStatus};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, PoisonError};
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

/// How much of a failed check after an edit goes back, and how long it may run.
const DIAGNOSTICS: usize = 4000;
const DIAGNOSE_TIME: Duration = Duration::from_secs(60);
/// Longest a tool may take in an ACP session, where gemini-cli gives up on a
/// call after ten minutes and there is nowhere to ask it to wait longer.
const SESSION_CALL: Duration = Duration::from_secs(570);
const QUIET: Duration = Duration::from_secs(90);
/// Quiet thinking time before showing `thinking Ns` in the footer.
const THINKING_SHOW: Duration = Duration::from_secs(30);
/// Time to wait after the first Esc before sending a second Esc.
const CANCEL_ESCALATE: Duration = Duration::from_secs(10);
/// Brief pause after cancellation before injecting an automatic retry prompt.
const RETRY_SETTLE: Duration = Duration::from_millis(500);
/// Prompt sent after a stalled thinking turn is cancelled automatically.
const STALL_RETRY_PROMPT: &str = "The previous response stalled while thinking and was cancelled. \
    Continue from where you left off.";
/// How often the same call may be refused or fail in one turn.
const REPEATS: u32 = 3;

/// How our request for a fix after a turn begins.
/// Sent with every prompt on gemini-cli's screen: what long conversations lose.
const REMINDER: &str = "[gemini-rs] State only what you have read or run in this session. Before \
    finishing, check every requirement the user gave and say what is unverified.";
/// What gemini-cli reports as the reply when the model wrote none.
const NO_REPLY: &str = "[no response text]";
const EMPTY_REPLY: &str = "Your last reply was empty.";
const CHECK_FAILED: &str = "The check run after your changes failed.";
pub const UNVERIFIED: &str = "[gemini-rs] You changed code and have not built or tested it.";
/// Calls between two reminders of what was asked, for work long enough to have
/// its history summarised.
const REMIND_EVERY: u32 = 15;
/// Files that are nothing to build or test.
const PROSE: [&str; 4] = ["md", "txt", "rst", "adoc"];

/// The turn on gemini-cli's screen, as its hooks tell of it.
#[derive(Default)]
pub struct Turn {
    /// Where to keep what a turn changed, for undoing it later.
    pub journal: Option<PathBuf>,
    /// The check a turn that changed something must pass, and the fixes to ask
    /// for when it does not.
    pub verify: Option<(String, u32)>,
    /// Set when files can change by other hands than our tools'.
    pub any_change: bool,
    /// gemini-cli's record of the conversation.
    transcript: Option<PathBuf>,
    /// Counts the turns; 0 while gemini-cli's hooks have announced none.
    pub id: u64,
    before: Option<Snapshot>,
    changed: bool,
    /// Whether a tool of ours has been called in this turn.
    used: bool,
    /// Whether an empty reply of this turn has been asked about.
    nudged: bool,
    attempts: u32,
    retried: bool,
    /// Whether code has changed with nothing run since.
    pub unverified: bool,
    /// Whether this turn has been sent back for that.
    gated: bool,
    /// Tool calls of the session, for the reminders.
    calls: u32,
    /// Whether a tool of ours has been called.
    pub called: bool,
}

impl Turn {
    /// Forgets what the last prompt left unverified.
    pub fn reset_gate(&mut self) {
        self.unverified = false;
        self.gated = false;
    }
}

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
            // Reading outside the workspace or its secrets is still asked.
            Self::Auto => request.kind != "read",
            Self::Default | Self::Plan => false,
        }
    }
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
    /// Where gemini-cli reaches our tools.
    pub tools: Option<Endpoint>,
    /// Whether to offer the file and command tools, not only check and delegate.
    pub files: bool,
    /// Where the call being served reports how far it is.
    progress: Option<Progress>,
    /// What is known of the turn on gemini-cli's screen.
    pub turn: Turn,
    /// The verification command behind the `check` tool.
    pub check: Option<String>,
    /// Run after each edit; its failure is returned with the edit.
    pub on_edit: Option<String>,
    pub delegate: Option<Box<Delegate>>,
    /// Behind gemini-cli's own screen, which does the asking.
    pub hosted: bool,
    /// Started in yolo mode: auto-confirm safe interactive shell prompts.
    pub yolo: bool,
    background: Background,
    /// An image or PDF that goes along with the current tool result.
    attachment: Option<Value>,
    pub permissions: Permissions,
    /// Whether instruction files in folders go along with what is found there.
    pub instructions: bool,
    /// The folders whose instructions have gone along already.
    told: HashSet<PathBuf>,
    seen: Seen,
    pub ledger: Ledger,
    /// Silence during a turn that is worth telling the user about.
    pub quiet: Duration,
    /// Quiet thinking time before showing `thinking Ns` in the footer.
    pub thinking_show: Duration,
    /// Optional silence limit after which the watchdog cancels the turn.
    pub stall_timeout: Option<Duration>,
    /// Maximum automatic retries after a stall cancellation (0 = cancel only).
    pub stall_retries: u32,
    /// Wait before sending a second Esc if cancellation has not completed.
    pub cancel_escalate: Duration,
    /// Brief settle delay after cancellation before injecting a retry prompt.
    pub retry_settle: Duration,
    /// Optional path to append stall/recovery diagnostic events (JSONL).
    pub stall_log: Option<PathBuf>,
    /// Shared signals with the PTY relay and statusline in native mode.
    pub watch: Option<Arc<Watch>>,
    /// When the current hosted turn last showed activity.
    turn_quiet: Option<Instant>,
    /// Transcript byte length last seen during the current hosted turn.
    turn_transcript_len: u64,
    /// Keystroke count last seen from the PTY relay.
    last_keystrokes: u64,
    /// Screen progress counter last seen from the statusline overlay.
    last_screen_progress: u64,
    /// When the first Esc was injected for the current stall.
    stall_cancel_sent_at: Option<Instant>,
    /// Whether a second Esc has already been sent for the current stall.
    stall_escalated: bool,
    /// Automatic retries already used for the current user turn.
    stall_retries_used: u32,
    /// When a stall-cancelled turn finished cancelling and awaits retry injection.
    pending_retry_at: Option<Instant>,
    /// Number of times the watchdog requested a stall cancel.
    stall_cancels: u32,
    /// Number of automatic stall retries injected.
    stall_retries_sent: u32,
    /// The call that keeps being refused or failing, and how many times.
    stuck: (String, u32),
    /// The tool call the agent last announced and has not finished.
    running: String,
    /// How long to wait after `SessionEnd` (exit) before stopping a hung gemini.
    pub exit_grace: Duration,
    /// When `SessionEnd` (exit) fired and how many interrupts had occurred.
    exiting: Option<(Instant, usize)>,
    /// Whether `host()` had to stop a gemini that hung during exit cleanup.
    forced_exit: bool,
}

/// How long gemini-cli gets to finish its own exit cleanup after `SessionEnd`.
const EXIT_GRACE: Duration = Duration::from_secs(5);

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
            tools: None,
            files: false,
            progress: None,
            turn: Turn::default(),
            check: None,
            on_edit: None,
            delegate: None,
            hosted: false,
            yolo: false,
            background: Background::default(),
            attachment: None,
            permissions: Permissions::default(),
            instructions: false,
            told: HashSet::new(),
            seen: Seen::default(),
            ledger: Ledger::default(),
            quiet: QUIET,
            thinking_show: THINKING_SHOW,
            stall_timeout: None,
            stall_retries: 0,
            cancel_escalate: CANCEL_ESCALATE,
            retry_settle: RETRY_SETTLE,
            stall_log: None,
            watch: None,
            turn_quiet: None,
            turn_transcript_len: 0,
            last_keystrokes: 0,
            last_screen_progress: 0,
            stall_cancel_sent_at: None,
            stall_escalated: false,
            stall_retries_used: 0,
            pending_retry_at: None,
            stall_cancels: 0,
            stall_retries_sent: 0,
            stuck: (String::new(), 0),
            running: String::new(),
            exit_grace: EXIT_GRACE,
            exiting: None,
            forced_exit: false,
        }
    }

    pub fn forced_exit(&self) -> bool {
        self.forced_exit
    }

    pub fn stall_cancels(&self) -> u32 {
        self.stall_cancels
    }

    pub fn stall_retries_sent(&self) -> u32 {
        self.stall_retries_sent
    }

    fn log_stall(&self, event: &str, elapsed_s: u64, thinking: bool) {
        let Some(path) = self.stall_log.as_deref() else {
            return;
        };
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let ts = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        let entry = json!({
            "ts": ts,
            "event": event,
            "elapsed_s": elapsed_s,
            "thinking": thinking,
            "cancels": self.stall_cancels,
            "retries_used": self.stall_retries_used,
            "workspace": self.workspace.display().to_string(),
        });
        if let Ok(mut file) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
        {
            use std::io::Write;
            let _ = writeln!(file, "{entry}");
        }
    }

    fn clear_watch_timers(&self) {
        if let Some(watch) = &self.watch {
            watch.stalled.store(0, Ordering::Relaxed);
            watch.thinking_secs.store(0, Ordering::Relaxed);
        }
    }

    fn begin_turn_watch(&mut self) {
        self.turn_quiet = Some(Instant::now());
        self.stall_cancel_sent_at = None;
        self.stall_escalated = false;
        self.turn_transcript_len = self
            .turn
            .transcript
            .as_deref()
            .and_then(|p| std::fs::metadata(p).ok())
            .map_or(0, |m| m.len());
        self.last_keystrokes = self
            .watch
            .as_ref()
            .map_or(0, |w| w.keystrokes.load(Ordering::Relaxed));
        self.last_screen_progress = self
            .watch
            .as_ref()
            .map_or(0, |w| w.screen_progress.load(Ordering::Relaxed));
        self.clear_watch_timers();
    }

    fn end_turn_watch(&mut self) {
        self.turn_quiet = None;
        self.stall_cancel_sent_at = None;
        self.stall_escalated = false;
        self.clear_watch_timers();
    }

    fn poll_turn_watch(&mut self) {
        if let Some(at) = self.pending_retry_at {
            if let Some(watch) = &self.watch {
                let keys = watch.keystrokes.load(Ordering::Relaxed);
                if keys != self.last_keystrokes {
                    self.last_keystrokes = keys;
                    self.pending_retry_at = None;
                } else if at.elapsed() >= self.retry_settle {
                    self.pending_retry_at = None;
                    let payload = format!("{STALL_RETRY_PROMPT}\r").into_bytes();
                    *watch.inject.lock().unwrap_or_else(PoisonError::into_inner) = Some(payload);
                    self.stall_retries_used += 1;
                    self.stall_retries_sent += 1;
                    let thinking = watch.thinking.load(Ordering::Relaxed);
                    self.log_stall("auto_retry", 0, thinking);
                }
            } else {
                self.pending_retry_at = None;
            }
        }
        let Some(since) = self.turn_quiet else {
            return;
        };
        if let Some(watch) = &self.watch {
            let keys = watch.keystrokes.load(Ordering::Relaxed);
            if keys != self.last_keystrokes {
                self.last_keystrokes = keys;
                self.turn_quiet = Some(Instant::now());
                self.stall_cancel_sent_at = None;
                self.stall_escalated = false;
                self.clear_watch_timers();
                return;
            }
            let progress = watch.screen_progress.load(Ordering::Relaxed);
            if progress != self.last_screen_progress {
                self.last_screen_progress = progress;
                self.turn_quiet = Some(Instant::now());
                self.stall_cancel_sent_at = None;
                self.stall_escalated = false;
                self.clear_watch_timers();
                return;
            }
        }
        if let Some(path) = self.turn.transcript.as_deref()
            && let Ok(meta) = std::fs::metadata(path)
        {
            let len = meta.len();
            if len > self.turn_transcript_len {
                let prev = self.turn_transcript_len;
                self.turn_transcript_len = len;
                if turns::cancelled(path, prev) {
                    let was_stall = self.stall_cancel_sent_at.is_some();
                    let thinking = self
                        .watch
                        .as_ref()
                        .is_some_and(|w| w.thinking.load(Ordering::Relaxed));
                    self.end_turn_watch();
                    if was_stall {
                        self.log_stall("cancelled", since.elapsed().as_secs(), thinking);
                        if self.stall_retries_used < self.stall_retries {
                            self.pending_retry_at = Some(Instant::now());
                        }
                    }
                    return;
                }
                self.turn_quiet = Some(Instant::now());
                self.stall_cancel_sent_at = None;
                self.stall_escalated = false;
                self.clear_watch_timers();
                return;
            }
        }
        let elapsed = since.elapsed();
        if let Some(watch) = &self.watch {
            let thinking = watch.thinking.load(Ordering::Relaxed);
            if let Some(sent_at) = self.stall_cancel_sent_at {
                if !self.stall_escalated && sent_at.elapsed() >= self.cancel_escalate {
                    watch.cancel.store(true, Ordering::SeqCst);
                    self.stall_escalated = true;
                    self.stall_cancels += 1;
                    self.log_stall("escalate_esc", elapsed.as_secs(), thinking);
                }
                return;
            }
            if elapsed >= self.quiet {
                watch
                    .stalled
                    .store(elapsed.as_secs().max(1), Ordering::Relaxed);
                watch.thinking_secs.store(0, Ordering::Relaxed);
            } else if thinking && elapsed >= self.thinking_show {
                watch
                    .thinking_secs
                    .store(elapsed.as_secs().max(1), Ordering::Relaxed);
                watch.stalled.store(0, Ordering::Relaxed);
            } else {
                self.clear_watch_timers();
            }
            if self.stall_timeout.is_some_and(|limit| elapsed >= limit) {
                watch.cancel.store(true, Ordering::SeqCst);
                self.stall_cancels += 1;
                self.stall_cancel_sent_at = Some(Instant::now());
                self.stall_escalated = false;
                self.clear_watch_timers();
                self.log_stall("cancel_esc", elapsed.as_secs(), thinking);
            }
        }
    }

    fn mcp_servers(&self) -> Value {
        let server = self.tools.iter().filter_map(|tools| {
            let command = std::env::current_exe().ok()?;
            Some(json!({"name": SERVER, "command": command,
                        "args": ["mcp-proxy", tools.socket()], "env": []}))
        });
        Value::Array(server.collect())
    }

    /// Whether the model works with our tools rather than gemini-cli's.
    pub fn owns_tools(&self) -> bool {
        self.files && self.tools.as_ref().is_some_and(|t| t.listed)
    }

    /// Answers whatever gemini-cli has asked of our tools.
    fn serve_tools(&mut self) {
        while let Some(request) = self.tools.as_mut().and_then(Endpoint::next_request) {
            // Only gemini-cli's screen leaves its turns to us.
            if self.hosted {
                // What was cancelled before this is over.
                self.interrupts.store(0, Ordering::SeqCst);
                if request.message["method"] == "grs/hook" {
                    let answer = self.hook(&request.message["params"]);
                    let id = request.message["id"].clone();
                    request.reply(&json!({"jsonrpc": "2.0", "id": id, "result": answer}));
                    continue;
                }
            }
            let offered = tools::definitions(self.files, self.delegate.is_some(), self.hosted);
            if request.message["method"] == "tools/list"
                && let Some(endpoint) = &mut self.tools
            {
                endpoint.listed = true;
            }
            let message = request.message.clone();
            self.progress = request.progress();
            let reply = mcp::answer(&message, &offered, |name, args| {
                // Only what was offered: with gemini-cli's tools ours stay off.
                if offered.iter().any(|tool| tool["name"] == name) {
                    self.call_tool(name, args)
                } else {
                    (format!("unknown tool: {name}"), true)
                }
            });
            if let Some(mut reply) = reply {
                if let Some(block) = self.attachment.take()
                    && let Some(content) = reply["result"]["content"].as_array_mut()
                {
                    content.push(block);
                }
                request.reply(&reply);
            }
        }
    }

    /// Serves the tools until `child`, the gemini on the screen, ends. If
    /// `SessionEnd` (exit) fired and `child` hangs during exit cleanup (e.g. a
    /// stuck hook), stop it after `exit_grace` or on Ctrl-C so the user gets
    /// their shell back.
    pub fn host(&mut self, child: &mut Child) -> io::Result<ExitStatus> {
        loop {
            self.serve_tools();
            self.poll_turn_watch();
            if let Some(status) = child.try_wait()? {
                self.end_turn_watch();
                return Ok(status);
            }
            if let Some((since, interrupts)) = self.exiting {
                let nudged = self.interrupts.load(Ordering::SeqCst) > interrupts;
                if nudged || since.elapsed() >= self.exit_grace {
                    self.forced_exit = true;
                    return terminate_child(child);
                }
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Runs one of our tools for the model. Returns its result and whether it
    /// failed.
    pub fn call_tool(&mut self, name: &str, args: &Value) -> (String, bool) {
        self.end_turn_watch();
        self.turn.called = true;
        self.turn.used = true;
        let (transcript, interrupts) = (self.turn.transcript.clone(), self.interrupts);
        let result = turns::while_watching(transcript.as_deref(), interrupts, || match name {
            "check" => self.run_check(),
            "plan" => self.ledger.plan(args),
            "delegate" => self.run_delegate(args),
            "review" => self.run_review(args),
            // Only about what the user already approved.
            "process_output" => {
                let id = args["id"].as_u64().unwrap_or_default();
                self.background.output(id).map_err(|e| e.to_string())
            }
            "stop_process" => {
                let id = args["id"].as_u64().unwrap_or_default();
                self.background.stop(id).map_err(|e| e.to_string())
            }
            _ => self.run_tool(name, args),
        });
        if self.hosted {
            self.begin_turn_watch();
        }
        // A helper may have edited, whatever it says of itself.
        self.turn.changed |= name == "delegate";
        self.record_turn();
        self.turn.calls += 1;
        let result = result.map(|mut text| {
            if self.turn.calls.is_multiple_of(REMIND_EVERY)
                && let Some(reminder) = self.ledger.reminder()
            {
                text += &format!("\n\n[gemini-rs reminder]\n{reminder}");
            }
            text
        });
        match result {
            Ok(text) => (text, false),
            Err(text) => (text, true),
        }
    }

    /// One of gemini-cli's hooks, at the start and end of a turn. Returns what
    /// the hook prints.
    fn hook(&mut self, input: &Value) -> Value {
        if let (Some(dir), Some(session)) = (&self.turn.journal, input["session_id"].as_str()) {
            self.ledger.open(dir, session);
        }
        if let Some(path) = input["transcript_path"].as_str() {
            self.turn.transcript = Some(path.into());
        }
        match input["hook_event_name"].as_str() {
            Some("BeforeAgent") => self.turn_begins(input["prompt"].as_str().unwrap_or_default()),
            Some("AfterAgent") => {
                let silent =
                    input["prompt_response"] == NO_REPLY && input["stop_hook_active"] != true;
                if silent && self.turn.used && !self.turn.nudged {
                    self.turn.nudged = true;
                    self.begin_turn_watch();
                    return json!({"decision": "deny", "reason": format!(
                        "{EMPTY_REPLY} Answer the user, or call the tool you need next.")});
                }
                if input["stop_hook_active"] != true
                    && let Some(reason) = self.send_back()
                {
                    self.begin_turn_watch();
                    return json!({"decision": "deny", "reason": reason});
                }
                let result = self.turn_ends();
                if result["decision"] == "deny" {
                    self.begin_turn_watch();
                } else {
                    let was_stall = self.stall_cancel_sent_at.is_some();
                    let reply = input["prompt_response"].as_str().unwrap_or("").trim();
                    let empty = reply.is_empty() || reply == NO_REPLY;
                    let elapsed_s = self.turn_quiet.map_or(0, |t| t.elapsed().as_secs());
                    let thinking = self
                        .watch
                        .as_ref()
                        .is_some_and(|w| w.thinking.load(Ordering::Relaxed));
                    self.end_turn_watch();
                    if was_stall && empty {
                        self.log_stall("cancelled", elapsed_s, thinking);
                        if self.stall_retries_used < self.stall_retries {
                            self.pending_retry_at = Some(Instant::now());
                        }
                    }
                }
                result
            }
            Some("SessionEnd") => {
                self.end_turn_watch();
                if matches!(input["reason"].as_str(), Some("exit" | "prompt_input_exit")) {
                    self.exiting.get_or_insert_with(|| {
                        (Instant::now(), self.interrupts.load(Ordering::SeqCst))
                    });
                }
                json!({})
            }
            _ => json!({}),
        }
    }

    fn turn_begins(&mut self, prompt: &str) -> Value {
        // Our own slash commands: answered here, without the model.
        if let Some(verb) = turns::command(prompt) {
            let text = match &self.turn.journal {
                Some(dir) => Journal {
                    dir,
                    workspace: &self.workspace,
                }
                .answer(verb),
                None => format!("gemini-rs: {verb} is not available here"),
            };
            return json!({"decision": "deny", "reason": text});
        }
        // So does our asking for the missing reply.
        if self.turn.nudged && prompt.starts_with(EMPTY_REPLY) {
            self.begin_turn_watch();
            return json!({});
        }
        if self.turn.gated && prompt.starts_with(UNVERIFIED) {
            self.begin_turn_watch();
            return json!({});
        }
        // Our own request for a fix carries on the same turn.
        if self.turn.retried && prompt.starts_with(CHECK_FAILED) {
            self.begin_turn_watch();
            return json!({});
        }
        if prompt.starts_with(STALL_RETRY_PROMPT) {
            self.begin_turn_watch();
            return json!({});
        }
        self.stall_retries_used = 0;
        self.pending_retry_at = None;
        self.turn.retried = false;
        self.turn.used = false;
        self.turn.nudged = false;
        self.turn.unverified = false;
        self.turn.gated = false;
        self.ledger.asked(prompt);
        self.turn.attempts = 0;
        self.turn.changed = self.turn.any_change;
        self.turn.id += 1;
        self.turn.before = snapshot::take(&self.workspace).ok();
        let note = self.turn.journal.as_ref().and_then(|dir| {
            Journal {
                dir,
                workspace: &self.workspace,
            }
            .take_note()
        });
        let mut context = match note {
            Some(note) => format!("{note}\n{REMINDER}"),
            None => REMINDER.to_string(),
        };
        if let Some(open) = self.ledger.open_items() {
            context += &format!("\nYour list (plan tool):\n{open}");
        }
        let tools_missing = self.files && !self.tools.as_ref().is_some_and(|t| t.listed);
        if tools_missing {
            context += "\nWARNING: gemini-rs workspace tools (mcp_grs_*) were not loaded by \
                        gemini-cli in this session. Do not call mcp_grs_* tools; tell the user \
                        to check extension/MCP/folder-trust settings or restart with \
                        `gemini-rs --gemini-tools`.";
        }
        let mut response = json!({"hookSpecificOutput": {
            "hookEventName": "BeforeAgent", "additionalContext": context}});
        if tools_missing {
            response["systemMessage"] = json!(
                "gemini-rs: workspace tools (mcp_grs_*) were not loaded by gemini-cli; \
                 check extension/MCP/folder-trust settings or restart with \
                 `gemini-rs --gemini-tools`"
            );
        }
        self.begin_turn_watch();
        response
    }

    /// What to say to a turn that is about to end with its code never built or
    /// tested; once. A check of the user's own does that job.
    pub fn send_back(&mut self) -> Option<String> {
        if !self.turn.unverified || self.turn.gated || self.turn.verify.is_some() {
            return None;
        }
        self.turn.gated = true;
        let hint = rules::suggested_check(&self.workspace).map_or(String::new(), |command| {
            format!(" (for example `{command}`)")
        });
        Some(format!(
            "{UNVERIFIED} Run the build or tests that cover it{hint}, or say why you cannot."
        ))
    }

    fn turn_ends(&mut self) -> Value {
        self.record_turn();
        let Some((command, retries)) = self.turn.verify.clone() else {
            return json!({});
        };
        let unchanged =
            self.turn.before.is_some() && self.turn.before == snapshot::take(&self.workspace).ok();
        if !self.turn.changed || unchanged {
            return json!({});
        }
        let (transcript, interrupts) = (self.turn.transcript.clone(), self.interrupts);
        let check = turns::while_watching(transcript.as_deref(), interrupts, || {
            verify::run(&command, &self.workspace, interrupts)
        });
        let message = |text: String| json!({"systemMessage": format!("gemini-rs: {text}")});
        match check {
            Err(e) => message(format!("{command} could not run: {e}")),
            Ok(check) if check.ok => message(format!("{command} passed")),
            Ok(check) if self.turn.attempts < retries && !self.interrupted() => {
                self.turn.attempts += 1;
                self.turn.retried = true;
                json!({"decision": "deny", "reason": format!(
                    "{CHECK_FAILED} Fix the cause; do not weaken or skip the check \
                     `{command}`. Its output ends with:\n\n{}", check.output)})
            }
            Ok(_) => message(format!("{command} still fails")),
        }
    }

    /// Keeps the files as this turn has left them so far.
    fn record_turn(&self) {
        let (Some(dir), Some(before)) = (&self.turn.journal, &self.turn.before) else {
            return;
        };
        if !self.turn.changed {
            return;
        }
        let Ok(after) = snapshot::take(&self.workspace) else {
            return;
        };
        if after == *before {
            return;
        }
        let journal = Journal {
            dir,
            workspace: &self.workspace,
        };
        let change = Change {
            id: self.turn.id,
            before: before.clone(),
            after,
        };
        // The work goes on; only undoing it from outside is lost.
        let _ = journal.record(&change);
    }

    fn run_check(&mut self) -> Result<String, String> {
        let command = self
            .check
            .clone()
            .ok_or("the user has set no check command")?;
        self.ui.notice(&format!("check: {command}"));
        let progress = &mut self.progress;
        let mut watch = |elapsed, output: &[u8]| {
            if let Some(progress) = progress {
                progress.report(elapsed, output);
            }
        };
        let limit = if self.hosted {
            verify::CHECK_TIME
        } else {
            verify::CHECK_TIME.min(SESSION_CALL)
        };
        let check = verify::run_reporting(
            &command,
            &self.workspace,
            self.interrupts,
            limit,
            &mut watch,
        )
        .map_err(|e| format!("the check could not run: {e}"))?;
        self.turn.unverified = false;
        let verdict = if check.ok { "passed" } else { "FAILED" };
        Ok(format!("{verdict}\n\n{}", check.output))
    }

    fn run_review(&mut self, args: &Value) -> Result<String, String> {
        let delegate = self.delegate.as_ref().ok_or("subagents are turned off")?;
        let request = review::request(&self.workspace, args["focus"].as_str())
            .map_err(|e| format!("the change could not be read: {e}"))?;
        let Some(request) = request else {
            return Ok("nothing uncommitted to review".into());
        };
        self.ui
            .notice("review: a fresh session looks at the uncommitted changes");
        let mut report = delegate(&[request.prompt])
            .pop()
            .ok_or("the reviewer gave no answer")?
            .map_err(|e| format!("the review failed: {e}"))?;
        for note in request.notes {
            report += &format!("\n\n({note})");
        }
        Ok(report)
    }

    fn run_delegate(&mut self, args: &Value) -> Result<String, String> {
        let tasks: Option<Vec<String>> = args["tasks"]
            .as_array()
            .filter(|t| (1..=MAX_TASKS).contains(&t.len()))
            .and_then(|t| t.iter().map(|v| v.as_str().map(String::from)).collect());
        let tasks = tasks.ok_or(format!("tasks must be 1 to {MAX_TASKS} strings"))?;
        let delegate = self.delegate.as_ref().ok_or("subagents are turned off")?;
        self.ui.notice(&format!("delegate: {}", tasks.join(" | ")));
        let reports: Vec<String> = delegate(&tasks)
            .into_iter()
            .zip(1..)
            .map(|(result, number)| match result {
                Ok(answer) => format!("## Subagent {number}\n\n{answer}"),
                Err(e) => format!("## Subagent {number} failed\n\n{e}"),
            })
            .collect();
        Ok(reports.join("\n\n"))
    }

    fn run_tool(&mut self, name: &str, args: &Value) -> Result<String, String> {
        let call = tools::prepare(name, args, &self.workspace)?;
        let request = call.request;
        // gemini-cli's plan mode does not reach our tools.
        if self.info.plan && CHANGING.contains(&request.kind.as_str()) {
            self.ui
                .notice(&format!("blocked (plan mode): {}", request.title));
            return Err("refused: plan mode is read only".into());
        }
        // What was never looked at is not to be replaced as a whole.
        if name == "write"
            && let Some(diff) = request.diffs.first()
            && !diff.old.is_empty()
            && !self.seen.whole(&diff.path, &diff.old)
            // The policy's reason is the one to give, where it has one.
            && evaluate(&request, &self.workspace) == Decision::Ask
        {
            return Err(
                "the file has not been read whole, or has changed since; read all of \
                 it first, or change part of it with edit"
                    .into(),
            );
        }
        let title = match name {
            "run_command" => format!("run: {}", request.title),
            _ => request.title.clone(),
        };
        self.ui.notice(&title);
        self.running = title;
        if self.interrupted() {
            return Err("cancelled by the user".into());
        }
        match self.judge(&request, true) {
            Ok(()) => {}
            Err(Some(reason)) => {
                return Err(format!("refused by policy ({reason}), not by the user"));
            }
            Err(None) if self.hosted && request.kind == "read" => {
                return Err(
                    "outside the workspace or protected, so it needs the user's \
                     approval: use read_outside for a single file"
                        .into(),
                );
            }
            Err(None) => return Err("the user refused this call".into()),
        }
        let permissions = &self.permissions;
        let hidden = |path: &Path| is_protected(path) || permissions.hides(path);
        // What an edit changes is only known whole if the file was before.
        let known = match (name, request.diffs.first()) {
            ("write", Some(_)) => true,
            (_, Some(diff)) => self.seen.whole(&diff.path, &diff.old),
            _ => false,
        };
        let mut result = match call.job {
            Job::Read {
                path,
                offset,
                limit,
            } => {
                let part = tools::read(&path, offset, limit)?;
                self.seen.part(&path, &part.content, offset, part.last);
                part.text
            }
            Job::Start { command, directory } => {
                let id = self
                    .background
                    .start(&command, &directory, tools::LIMIT)
                    .map_err(|e| e.to_string())?;
                format!("started in the background with id {id}")
            }
            Job::Run {
                command,
                directory,
                timeout,
            } => {
                let auto_confirm = self.yolo || self.info.access == Access::Auto;
                let progress = &mut self.progress;
                let mut watch = |elapsed, output: &[u8]| {
                    if let Some(progress) = progress {
                        progress.report(elapsed, output);
                    }
                };
                // The call itself would be given up first.
                let timeout = if self.hosted {
                    timeout
                } else {
                    timeout.min(SESSION_CALL)
                };
                tools::run_command_with(
                    &command,
                    &directory,
                    timeout,
                    self.interrupts,
                    auto_confirm,
                    &mut watch,
                )?
            }
            Job::Attach { path, mime } => {
                self.attachment = Some(tools::attachment(&path, mime)?);
                format!("the {mime} file is attached")
            }
            job => tools::run(job, &self.workspace, &hidden, self.interrupts)?,
        };
        if known && let Some(diff) = request.diffs.first() {
            self.seen.all(&diff.path, &diff.new);
        }
        match name {
            "edit" | "write" => {
                self.turn.unverified |= request.paths.iter().any(|path| {
                    let kind = path.extension().and_then(|e| e.to_str());
                    !kind.is_some_and(|kind| PROSE.contains(&kind))
                });
            }
            "run_command" => self.turn.unverified &= only_looks(&request.title),
            _ => {}
        }
        if self.instructions && matches!(name, "read" | "list" | "edit" | "write") {
            for path in &request.paths {
                result += &self.folder_instructions(path, name == "list");
            }
        }
        if request.kind == "edit"
            && let Some(command) = &self.on_edit
        {
            let ran = verify::run_limited(
                command,
                &self.workspace,
                self.interrupts,
                DIAGNOSTICS,
                DIAGNOSE_TIME,
            );
            match ran {
                Ok(ran) if ran.code == Some(0) => {}
                Ok(ran) => {
                    result += &format!("\n\nThe check run after each edit failed:\n{}", ran.output);
                }
                Err(e) => result += &format!("\n\n(the check after edits could not run: {e})"),
            }
        }
        Ok(result)
    }

    /// The instructions of the folders on the way to `path` that have not gone
    /// along yet. The workspace's own are in the system prompt.
    fn folder_instructions(&mut self, path: &Path, folder: bool) -> String {
        let mut text = String::new();
        let (Ok(root), Ok(path)) = (self.workspace.canonicalize(), path.canonicalize()) else {
            return text;
        };
        let start = if folder { Some(&*path) } else { path.parent() };
        let Some(inside) = start.and_then(|p| p.strip_prefix(&root).ok()) else {
            return text;
        };
        let mut at = root.clone();
        for part in inside {
            at.push(part);
            if self.told.contains(&at) {
                continue;
            }
            if let Some((name, found)) = rules::folder_instructions(&root, &at) {
                let shown = at.strip_prefix(&root).unwrap_or(&at).display();
                text += &format!("\n\n# Instructions for {shown}/ ({name})\n\n{found}");
                self.told.insert(at.clone());
            }
        }
        text
    }

    /// Applies the policy, the user's rules and the permission mode, asking the
    /// user if they leave it open. `Err` carries the reason of a policy.
    fn judge(&mut self, request: &ToolRequest, own: bool) -> Result<(), Option<String>> {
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
            self.ui
                .notice(&format!("blocked ({reason}): {}", request.title));
            self.stall(&request.title);
            return Err(Some(reason));
        }
        // Reading the workspace needs no question; secrets and the rest do.
        let harmless = own
            && request.kind == "read"
            && !request.paths.is_empty()
            && request
                .paths
                .iter()
                .all(|path| relative(path, &self.workspace).is_some_and(|p| !is_protected(&p)));
        let approved = match ruled {
            _ if harmless => true,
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
        if !approved {
            self.stall(&request.title);
            return Err(None);
        }
        self.stuck = (String::new(), 0);
        if CHANGING.contains(&request.kind.as_str()) {
            self.info.changes += 1;
            self.turn.changed = true;
        }
        Ok(())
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
        if self.owns_tools() {
            // Our tools enforce it; gemini-cli's plan mode would block them.
            if (mode == "plan") != self.info.plan {
                self.notes.push(match mode {
                    "plan" => "Plan mode: investigate and propose; changes are refused.".into(),
                    _ => "Plan mode has ended; changes are allowed again.".into(),
                });
            }
        } else {
            let params = json!({"sessionId": self.info.session, "modeId": mode});
            self.request("session/set_mode", params)?;
        }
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
        let mut stall_cancelled_at: Option<Instant> = None;
        let mut heard = Instant::now();
        let mut pointed_out = false;
        loop {
            self.serve_tools();
            let presses = self.interrupts.load(Ordering::SeqCst);
            let stuck = method == PROMPT && self.stuck.1 >= REPEATS;
            let stalled = method == PROMPT
                && self
                    .stall_timeout
                    .is_some_and(|limit| heard.elapsed() >= limit);
            if (presses > 0 || stuck || stalled) && method == PROMPT && !cancel_sent {
                if stuck {
                    self.ui
                        .notice("stopping: the same call keeps being refused or failing");
                } else if stalled && let Some(limit) = self.stall_timeout {
                    let running = match self.running.as_str() {
                        "" => String::new(),
                        tool => format!(" (last tool: {tool})"),
                    };
                    self.ui.notice(&format!(
                        "cancelling: nothing heard for {}s{running}",
                        limit.as_secs()
                    ));
                    stall_cancelled_at = Some(Instant::now());
                    self.stall_cancels += 1;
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
                    if stall_cancelled_at.is_some_and(|at| at.elapsed() >= self.exit_grace) {
                        return Err(io::Error::new(
                            io::ErrorKind::TimedOut,
                            "turn stalled and did not respond to cancel",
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
                // Our own tools announce themselves when they run.
                if let Some(title) = update["title"].as_str()
                    && !update["toolCallId"]
                        .as_str()
                        .is_some_and(|id| id.starts_with("mcp_rs_"))
                {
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
        // Our tools ask for approval themselves, when they are called.
        let ours = self.tools.is_some() && mcp["server_name"] == SERVER;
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

    /// Decides a call gemini-cli asks about.
    fn decide(&mut self, request: &ToolRequest) -> bool {
        match self.judge(request, false) {
            Ok(()) => true,
            Err(reason) => {
                if let Some(reason) = reason {
                    self.notes.push(format!(
                        "Refused by policy ({reason}), not by the user: {}",
                        request.title
                    ));
                }
                false
            }
        }
    }
}

fn terminate_child(child: &mut Child) -> io::Result<ExitStatus> {
    // SAFETY: kill only takes a pid we own and a signal number.
    unsafe {
        libc::kill(child.id() as libc::pid_t, libc::SIGTERM);
    }
    let deadline = Instant::now() + Duration::from_millis(500);
    while Instant::now() < deadline {
        if let Some(status) = child.try_wait()? {
            return Ok(status);
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let _ = child.kill();
    child.wait()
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

#[cfg(test)]
mod tests {
    use super::*;

    struct DummyTransport;
    impl Transport for DummyTransport {
        fn send(&mut self, _: &Value) -> io::Result<()> {
            Err(io::ErrorKind::Unsupported.into())
        }
        fn recv(&mut self, _: Option<Duration>) -> io::Result<Value> {
            Err(io::ErrorKind::Unsupported.into())
        }
    }

    struct DummyUi;
    impl Ui for DummyUi {
        fn agent_text(&mut self, _: &str) {}
        fn notice(&mut self, _: &str) {}
        fn approve(&mut self, _: &ToolRequest) -> bool {
            false
        }
    }

    #[test]
    fn before_agent_warns_when_own_tools_were_never_listed() {
        let mut client = Client::new(DummyTransport, DummyUi, PathBuf::from("."));
        client.files = true;
        client.hosted = true;
        client.tools = Some(Endpoint::open().unwrap());

        let missing = client.turn_begins("hello");
        assert!(
            missing["hookSpecificOutput"]["additionalContext"]
                .as_str()
                .is_some_and(|s| s.contains("mcp_grs_*")),
            "{missing}"
        );
        assert!(
            missing["systemMessage"]
                .as_str()
                .is_some_and(|s| s.contains("mcp_grs_*")),
            "{missing}"
        );

        client.tools.as_mut().unwrap().listed = true;
        let listed = client.turn_begins("hello again");
        assert!(
            !listed["hookSpecificOutput"]["additionalContext"]
                .as_str()
                .unwrap_or_default()
                .contains("mcp_grs_*"),
            "{listed}"
        );
        assert!(listed["systemMessage"].is_null(), "{listed}");
    }

    #[test]
    fn host_stops_child_that_hangs_after_session_end_exit() {
        use std::io::{BufRead, BufReader, Write};
        use std::os::unix::net::UnixStream;
        use std::process::Command;

        let mut client = Client::new(DummyTransport, DummyUi, PathBuf::from("."));
        client.hosted = true;
        client.exit_grace = Duration::from_millis(200);
        let endpoint = Endpoint::open().unwrap();
        let sock = endpoint.socket();
        client.tools = Some(endpoint);

        // Simulate a gemini-cli that hangs forever during exit cleanup.
        let mut child = Command::new("sleep").arg("60").spawn().unwrap();
        let notifier = std::thread::spawn(move || {
            // SessionEnd with reason "clear" must not stop the child.
            let mut stream = UnixStream::connect(&sock).unwrap();
            let clear = json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "grs/hook",
                "params": {"hook_event_name": "SessionEnd", "reason": "clear"}
            });
            writeln!(stream, "{clear}").unwrap();
            let mut line = String::new();
            BufReader::new(stream).read_line(&mut line).unwrap();

            // SessionEnd with reason "exit" starts the exit watchdog.
            let mut stream = UnixStream::connect(&sock).unwrap();
            let exit = json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "grs/hook",
                "params": {"hook_event_name": "SessionEnd", "reason": "exit"}
            });
            writeln!(stream, "{exit}").unwrap();
            let mut line = String::new();
            BufReader::new(stream).read_line(&mut line).unwrap();
        });

        let started = Instant::now();
        let status = client.host(&mut child).unwrap();
        notifier.join().unwrap();
        assert!(client.forced_exit(), "expected watchdog to stop child");
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "host hung for {:?} (status={status})",
            started.elapsed()
        );
    }

    #[test]
    fn turn_watchdog_warns_cancels_and_clears_on_after_agent() {
        let dir = std::env::temp_dir().join(format!("gemini-rs-watch-turn-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let watch = Arc::new(Watch::default());
        let mut client = Client::new(DummyTransport, DummyUi, dir.clone());
        client.hosted = true;
        client.watch = Some(Arc::clone(&watch));
        client.quiet = Duration::from_millis(30);
        client.stall_timeout = Some(Duration::from_millis(120));

        // Before a turn starts, polling does nothing.
        client.poll_turn_watch();
        assert_eq!(watch.stalled.load(Ordering::Relaxed), 0);
        assert!(!watch.cancel.load(Ordering::SeqCst));

        // BeforeAgent starts the watch.
        client.hook(&json!({"hook_event_name": "BeforeAgent", "prompt": "think hard"}));
        std::thread::sleep(Duration::from_millis(45));
        client.poll_turn_watch();
        assert!(
            watch.stalled.load(Ordering::Relaxed) >= 1,
            "expected stall indicator after quiet threshold"
        );
        assert!(!watch.cancel.load(Ordering::SeqCst));

        // Keystroke resets the stall timer.
        watch.keystrokes.fetch_add(1, Ordering::Relaxed);
        client.poll_turn_watch();
        assert_eq!(watch.stalled.load(Ordering::Relaxed), 0);

        // Exceeding stall_timeout sets cancel flag once.
        std::thread::sleep(Duration::from_millis(135));
        client.poll_turn_watch();
        assert!(watch.cancel.swap(false, Ordering::SeqCst));
        assert_eq!(client.stall_cancels(), 1);
        assert_eq!(watch.stalled.load(Ordering::Relaxed), 0);

        // AfterAgent clears the active turn watch.
        client.hook(&json!({"hook_event_name": "AfterAgent", "prompt_response": "done"}));
        std::thread::sleep(Duration::from_millis(135));
        client.poll_turn_watch();
        assert!(!watch.cancel.load(Ordering::SeqCst));
        assert_eq!(client.stall_cancels(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn turn_watchdog_stops_when_transcript_records_cancellation() {
        let dir =
            std::env::temp_dir().join(format!("gemini-rs-watch-cancel-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let transcript = dir.join("transcript.jsonl");
        std::fs::write(&transcript, "{\"type\":\"user\",\"content\":\"hi\"}\n").unwrap();

        let watch = Arc::new(Watch::default());
        let mut client = Client::new(DummyTransport, DummyUi, PathBuf::from("."));
        client.hosted = true;
        client.watch = Some(Arc::clone(&watch));
        client.quiet = Duration::from_millis(20);
        client.stall_timeout = Some(Duration::from_millis(50));

        client.hook(&json!({
            "hook_event_name": "BeforeAgent",
            "prompt": "hi",
            "transcript_path": transcript.to_str().unwrap(),
        }));
        {
            use std::io::Write;
            let mut f = std::fs::OpenOptions::new()
                .append(true)
                .open(&transcript)
                .unwrap();
            writeln!(
                f,
                "{{\"type\":\"info\",\"content\":\"Request cancelled.\"}}"
            )
            .unwrap();
        }
        client.poll_turn_watch();
        std::thread::sleep(Duration::from_millis(70));
        client.poll_turn_watch();
        assert!(!watch.cancel.load(Ordering::SeqCst));
        assert_eq!(watch.stalled.load(Ordering::Relaxed), 0);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn acp_request_cancels_and_times_out_when_stalled() {
        struct SilentTransport {
            sent: Vec<Value>,
        }
        impl Transport for SilentTransport {
            fn send(&mut self, message: &Value) -> io::Result<()> {
                self.sent.push(message.clone());
                Ok(())
            }
            fn recv(&mut self, _: Option<Duration>) -> io::Result<Value> {
                std::thread::sleep(Duration::from_millis(10));
                Err(io::Error::new(io::ErrorKind::TimedOut, "quiet"))
            }
        }

        let transport = SilentTransport { sent: Vec::new() };
        let mut client = Client::new(transport, DummyUi, PathBuf::from("."));
        client.info.session = "s1".into();
        client.quiet = Duration::from_millis(20);
        client.stall_timeout = Some(Duration::from_millis(50));
        client.exit_grace = Duration::from_millis(50);

        let err = client.request(PROMPT, json!({})).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        assert_eq!(client.stall_cancels(), 1);
        assert!(
            client
                .transport
                .sent
                .iter()
                .any(|m| m["method"] == "session/cancel"),
            "expected session/cancel in {:?}",
            client.transport.sent
        );
    }

    #[test]
    fn turn_watchdog_escalates_esc_retries_once_and_logs() {
        use std::io::Write;

        let dir =
            std::env::temp_dir().join(format!("gemini-rs-watch-retry-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let transcript = dir.join("transcript.jsonl");
        let log_path = dir.join("stalls.log");
        std::fs::write(&transcript, "{\"type\":\"user\",\"content\":\"go\"}\n").unwrap();

        let watch = Arc::new(Watch::default());
        watch.thinking.store(true, Ordering::Relaxed);
        let mut client = Client::new(DummyTransport, DummyUi, dir.clone());
        client.hosted = true;
        client.watch = Some(Arc::clone(&watch));
        client.thinking_show = Duration::from_millis(15);
        client.quiet = Duration::from_millis(30);
        client.stall_timeout = Some(Duration::from_millis(50));
        client.cancel_escalate = Duration::from_millis(35);
        client.retry_settle = Duration::from_millis(25);
        client.stall_retries = 1;
        client.stall_log = Some(log_path.clone());

        client.hook(&json!({
            "hook_event_name": "BeforeAgent",
            "prompt": "go",
            "transcript_path": transcript.to_str().unwrap(),
        }));

        // Thinking indicator appears before stall threshold.
        std::thread::sleep(Duration::from_millis(20));
        client.poll_turn_watch();
        assert!(watch.thinking_secs.load(Ordering::Relaxed) >= 1);

        // Screen progress resets quiet timer.
        watch.screen_progress.fetch_add(1, Ordering::Relaxed);
        client.poll_turn_watch();
        assert_eq!(watch.thinking_secs.load(Ordering::Relaxed), 0);

        // Exceed stall_timeout -> 1st Esc.
        std::thread::sleep(Duration::from_millis(60));
        client.poll_turn_watch();
        assert!(watch.cancel.swap(false, Ordering::SeqCst));
        assert_eq!(client.stall_cancels(), 1);

        // Still not cancelled after cancel_escalate -> 2nd Esc once.
        std::thread::sleep(Duration::from_millis(45));
        client.poll_turn_watch();
        assert!(watch.cancel.swap(false, Ordering::SeqCst));
        assert_eq!(client.stall_cancels(), 2);

        // No 3rd Esc on further polls.
        std::thread::sleep(Duration::from_millis(45));
        client.poll_turn_watch();
        assert!(!watch.cancel.load(Ordering::SeqCst));
        assert_eq!(client.stall_cancels(), 2);

        // Cancellation recorded -> retry scheduled and injected after retry_settle.
        {
            let mut f = std::fs::OpenOptions::new()
                .append(true)
                .open(&transcript)
                .unwrap();
            writeln!(
                f,
                "{{\"type\":\"info\",\"content\":\"Request cancelled.\"}}"
            )
            .unwrap();
        }
        client.poll_turn_watch();
        assert!(
            watch
                .inject
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .is_none()
        );
        std::thread::sleep(Duration::from_millis(35));
        client.poll_turn_watch();
        let injected = watch
            .inject
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
            .expect("expected auto-retry prompt");
        let injected = String::from_utf8(injected).unwrap();
        assert!(injected.starts_with(STALL_RETRY_PROMPT), "{injected}");
        assert!(injected.ends_with('\r'), "{injected:?}");
        assert_eq!(client.stall_retries_sent(), 1);

        // Second stall on the retried turn does NOT inject another retry (cap = 1).
        client.hook(&json!({
            "hook_event_name": "BeforeAgent",
            "prompt": STALL_RETRY_PROMPT,
            "transcript_path": transcript.to_str().unwrap(),
        }));
        std::thread::sleep(Duration::from_millis(60));
        client.poll_turn_watch();
        assert!(watch.cancel.swap(false, Ordering::SeqCst));
        {
            let mut f = std::fs::OpenOptions::new()
                .append(true)
                .open(&transcript)
                .unwrap();
            writeln!(
                f,
                "{{\"type\":\"info\",\"content\":\"Request cancelled.\"}}"
            )
            .unwrap();
        }
        client.poll_turn_watch();
        std::thread::sleep(Duration::from_millis(35));
        client.poll_turn_watch();
        assert!(
            watch
                .inject
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .is_none()
        );
        assert_eq!(client.stall_retries_sent(), 1);

        // Diagnostic log recorded all lifecycle events.
        let log = std::fs::read_to_string(&log_path).unwrap();
        for event in ["cancel_esc", "escalate_esc", "cancelled", "auto_retry"] {
            assert!(log.contains(event), "missing {event} in {log}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn turn_watchdog_cancels_pending_retry_when_user_types() {
        let dir = std::env::temp_dir().join(format!(
            "gemini-rs-watch-user-cancel-{}",
            std::process::id()
        ));
        let _ = std::fs::create_dir_all(&dir);
        let watch = Arc::new(Watch::default());
        let mut client = Client::new(DummyTransport, DummyUi, dir.clone());
        client.hosted = true;
        client.watch = Some(Arc::clone(&watch));
        client.stall_timeout = Some(Duration::from_millis(30));
        client.retry_settle = Duration::from_millis(40);
        client.stall_retries = 1;

        client.hook(&json!({"hook_event_name": "BeforeAgent", "prompt": "hi"}));
        std::thread::sleep(Duration::from_millis(40));
        client.poll_turn_watch();
        assert!(watch.cancel.swap(false, Ordering::SeqCst));

        // Empty AfterAgent schedules a retry, but a user keystroke cancels it.
        client.hook(&json!({"hook_event_name": "AfterAgent", "prompt_response": ""}));
        watch.keystrokes.fetch_add(1, Ordering::Relaxed);
        std::thread::sleep(Duration::from_millis(50));
        client.poll_turn_watch();
        assert!(
            watch
                .inject
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .is_none()
        );
        assert_eq!(client.stall_retries_sent(), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
