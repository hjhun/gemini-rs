use crate::client::Ui;
use crate::policy::{self, ToolRequest};
use crate::process::INTERRUPTS;
use crate::render::{self, Markdown};
use rustyline::error::ReadlineError;
use rustyline::{Behavior, Config, DefaultEditor};
use std::collections::HashSet;
use std::io::{self, IsTerminal, Write};
use std::sync::atomic::Ordering;
use std::sync::{Mutex, PoisonError};

/// Longest diff shown before the user asks for all of it.
const DIFF_LINES: usize = 60;

/// Held while printing or asking, so that parallel tasks do not interleave.
pub static TERMINAL: Mutex<()> = Mutex::new(());

/// Makes agent-controlled text safe to print: escape sequences could otherwise
/// repaint the approval prompt and disguise the command being approved.
pub fn sanitize(text: &str) -> String {
    text.chars()
        .map(|c| match c {
            '\n' | '\t' => c,
            // Bidirectional overrides reorder what the reader sees.
            '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' => '\u{fffd}',
            c if c.is_control() => '\u{fffd}',
            c => c,
        })
        .collect()
}

fn color(terminal: bool) -> bool {
    terminal && std::env::var_os("NO_COLOR").is_none()
}

/// Agent text goes to stdout; everything from gemini-rs itself goes to stderr.
pub struct TerminalUi {
    /// Set for a parallel task, whose text is held until it finishes.
    label: Option<String>,
    held: String,
    markdown: Markdown,
    /// Refuses everything: for a session that only reads.
    read_only: bool,
    /// Commands the user approved for the rest of this run.
    allowed: HashSet<String>,
    answer: String,
    /// Set while a session is replayed that the user has already seen.
    pub muted: bool,
}

impl Default for TerminalUi {
    fn default() -> Self {
        Self::new(None)
    }
}

impl TerminalUi {
    pub fn new(label: Option<String>) -> Self {
        let styled = label.is_none() && color(io::stdout().is_terminal());
        Self {
            label,
            held: String::new(),
            markdown: Markdown::new(styled),
            read_only: false,
            allowed: HashSet::new(),
            answer: String::new(),
            muted: false,
        }
    }

    pub fn reviewer() -> Self {
        Self {
            read_only: true,
            ..Self::new(None)
        }
    }

    /// The agent's text since the last call.
    pub fn take_answer(&mut self) -> String {
        std::mem::take(&mut self.answer)
    }

    /// Ends the current answer.
    pub fn finish(&mut self) {
        let rest = self.markdown.finish();
        match &self.label {
            None => println!("{rest}"),
            Some(label) => {
                let _guard = TERMINAL.lock().unwrap_or_else(PoisonError::into_inner);
                println!("\n===== {label} =====\n{}", std::mem::take(&mut self.held));
            }
        }
    }

    fn tag(&self) -> String {
        match &self.label {
            None => "[gemini-rs]".into(),
            Some(label) => format!("[{label}]"),
        }
    }

    fn show(&self, request: &ToolRequest, limit: usize) -> bool {
        let styled = color(io::stderr().is_terminal());
        eprintln!(
            "\n--- {} approval needed ({}) ---",
            self.tag(),
            sanitize(&request.kind)
        );
        eprintln!("{}", sanitize(&request.title));
        if !request.detail.is_empty() {
            eprintln!("{}", sanitize(&request.detail));
        }
        for path in &request.paths {
            eprintln!("  file: {}", sanitize(&path.display().to_string()));
        }
        let mut hidden = 0;
        for change in &request.diffs {
            let text = sanitize(&render::diff(&change.old, &change.new));
            for (number, line) in text.lines().enumerate() {
                if number >= limit {
                    hidden += 1;
                    continue;
                }
                let style = match line.chars().next() {
                    Some('+') if styled => render::GREEN,
                    Some('-') if styled => render::RED,
                    _ => "",
                };
                let reset = if style.is_empty() { "" } else { render::RESET };
                eprintln!("{style}{line}{reset}");
            }
        }
        if hidden > 0 {
            eprintln!("... {hidden} more lines, answer d to see them");
        }
        hidden > 0
    }
}

/// What "approve from now on" covers: this command in this directory.
fn approval_key(request: &ToolRequest) -> String {
    let directory = policy::directory(&request.detail).unwrap_or_default();
    format!("{directory}\0{}", request.title)
}

/// Drops keys pressed before the question was shown, so that a stray "y" cannot
/// approve something nobody has read.
fn discard_typeahead() {
    // SAFETY: tcflush only takes a descriptor and a flag; stdin stays open.
    unsafe {
        libc::tcflush(libc::STDIN_FILENO, libc::TCIFLUSH);
    }
}

fn ask(question: &str) -> String {
    let config = Config::builder().behavior(Behavior::PreferTerm).build();
    let Ok(mut editor) = DefaultEditor::with_config(config) else {
        return String::new();
    };
    discard_typeahead();
    match editor.readline(question) {
        Ok(answer) => answer.trim().to_lowercase(),
        Err(ReadlineError::Interrupted) => {
            INTERRUPTS.fetch_add(1, Ordering::SeqCst);
            String::new()
        }
        Err(_) => String::new(),
    }
}

impl Ui for TerminalUi {
    fn user_text(&mut self, text: &str) {
        if self.muted {
            return;
        }
        eprintln!("\n> {}", sanitize(text));
    }

    fn agent_text(&mut self, text: &str) {
        if self.muted {
            return;
        }
        let text = sanitize(text);
        self.answer.push_str(&text);
        let shown = self.markdown.push(&text);
        if self.label.is_some() {
            self.held.push_str(&shown);
        } else {
            print!("{shown}");
            let _ = io::stdout().flush();
        }
    }

    fn notice(&mut self, text: &str) {
        if self.muted {
            return;
        }
        let _guard = TERMINAL.lock().unwrap_or_else(PoisonError::into_inner);
        eprintln!("\n{} {}", self.tag(), sanitize(text));
    }

    fn approve(&mut self, request: &ToolRequest) -> bool {
        if self.read_only {
            self.notice(&format!("refused, review only reads: {}", request.title));
            return false;
        }
        // Edits share titles whatever their content, so only commands repeat.
        let command = request.kind == "execute";
        if command && self.allowed.contains(&approval_key(request)) {
            self.notice(&format!("approved earlier: {}", request.title));
            return true;
        }
        if !io::stdin().is_terminal() {
            self.notice(&format!("rejected, no terminal to ask: {}", request.title));
            return false;
        }
        let _guard = TERMINAL.lock().unwrap_or_else(PoisonError::into_inner);
        if INTERRUPTS.load(Ordering::SeqCst) > 0 {
            return false;
        }
        let truncated = self.show(request, DIFF_LINES);
        let question = if command {
            "allow once? [y/N, a = this command from now on] "
        } else {
            "allow once? [y/N] "
        };
        let mut answer = ask(question);
        if truncated && answer == "d" {
            self.show(request, usize::MAX);
            answer = ask(question);
        }
        if command && answer == "a" {
            self.allowed.insert(approval_key(request));
            return true;
        }
        matches!(answer.as_str(), "y" | "yes")
    }
}
