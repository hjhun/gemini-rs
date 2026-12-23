use gemini_rs::client::{Access, Client, McpServer};
use gemini_rs::commands::{self, Command};
use gemini_rs::parallel::{self, Parallel};
use gemini_rs::permissions::{self, Permissions};
use gemini_rs::process::{self, AgentProcess, INTERRUPTS};
use gemini_rs::rules;
use gemini_rs::ui::{TerminalUi, sanitize};
use gemini_rs::{mcp, snapshot, state, subagent, verify};
use rustyline::error::ReadlineError;
use rustyline::{
    Cmd, ConditionalEventHandler, DefaultEditor, Event, EventContext, EventHandler, KeyCode,
    KeyEvent, Modifiers, RepeatCount,
};
use std::io::{self, BufRead, IsTerminal};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, PoisonError};

const USAGE: &str = "usage: gemini-rs [options]
  -p, --prompt <text>    run one turn and exit
      --cwd <dir>        workspace (default: current directory)
      --agent-path <p>   gemini-cli executable (default: gemini)
  -c, --continue         resume the last session of this workspace
      --resume <id>      resume a session
      --model <id>       choose a model
      --plan             start in read-only plan mode
      --verify <cmd>     after a turn that changes something, this must pass
      --retries <n>      fixes to ask for when it fails (default: 3)
      --no-rules         do not add gemini-rs's working rules
      --no-subagents     do not give the model the delegate tool
      --install-rules    add the rules to ~/.gemini/GEMINI.md, so that they are
                         part of the system instruction (plain gemini too)
      --remove-rules     take them out again
      --parallel <file>  one task per line, each in its own git worktree
      --jobs <n>         parallel tasks at a time (default: 3)
      --verbose          show the agent's stderr
  -h, --help             show this help
  -V, --version          show the version";

const HELP: &str = "/help               this help
/model [id]         show or choose the model
Shift+Tab           cycle default, auto-edit (edits run unasked) and plan
/default, /plan     ask before each change, or only plan
/auto-edit, /auto   run edits unasked, or everything no rule denies
/verify [command]   set the check run after changes; without one, clear it
/usage              tokens used
/diff               what the last turn changed
/undo               put those files back
/review [focus]     have a second, read-only session review uncommitted changes
/fix                send that review to this session
/parallel <file>    run one task per line in separate git worktrees
/quit               leave
End a line with \\ to continue it. Ctrl-C cancels the current answer.";

struct Options {
    prompt: Option<String>,
    cwd: PathBuf,
    agent: String,
    resume: Option<String>,
    continue_last: bool,
    model: Option<String>,
    plan: bool,
    verify: Option<String>,
    retries: u32,
    rules: bool,
    subagents: bool,
    parallel: Option<PathBuf>,
    jobs: usize,
    verbose: bool,
    /// Where the MCP server finds the check command of the session it serves.
    check_file: Option<PathBuf>,
}

fn parse(mut args: impl Iterator<Item = String>) -> Result<Option<Options>, String> {
    let mut options = Options {
        prompt: None,
        cwd: PathBuf::from("."),
        agent: "gemini".into(),
        resume: None,
        continue_last: false,
        model: None,
        plan: false,
        verify: None,
        retries: 3,
        rules: true,
        subagents: true,
        parallel: None,
        jobs: 3,
        verbose: false,
        check_file: None,
    };
    while let Some(arg) = args.next() {
        let mut value = || args.next().ok_or(format!("{arg} needs a value"));
        let number = |text: String| text.parse().map_err(|_| format!("not a number: {text}"));
        match arg.as_str() {
            "-p" | "--prompt" => options.prompt = Some(value()?),
            "--cwd" => options.cwd = value()?.into(),
            "--agent-path" => options.agent = value()?,
            "-c" | "--continue" => options.continue_last = true,
            "--resume" => options.resume = Some(value()?),
            "--model" => options.model = Some(value()?),
            "--plan" => options.plan = true,
            "--verify" => options.verify = Some(value()?),
            "--retries" => options.retries = number(value()?)?,
            "--no-rules" => options.rules = false,
            "--no-subagents" => options.subagents = false,
            "--install-rules" => {
                let file = rules::install(&rules::home()).map_err(|e| e.to_string())?;
                println!("rules added to {}", file.display());
                return Ok(None);
            }
            "--remove-rules" => {
                let file = rules::remove(&rules::home()).map_err(|e| e.to_string())?;
                println!("rules removed from {}", file.display());
                return Ok(None);
            }
            "--parallel" => options.parallel = Some(value()?.into()),
            "--jobs" => options.jobs = number(value()?)? as usize,
            "--verbose" => options.verbose = true,
            "--check-file" => options.check_file = Some(value()?.into()),
            "-h" | "--help" => {
                println!("{USAGE}");
                return Ok(None);
            }
            "-V" | "--version" => {
                println!("gemini-rs {}", env!("CARGO_PKG_VERSION"));
                return Ok(None);
            }
            _ => return Err(format!("unknown argument: {arg}")),
        }
    }
    Ok(Some(options))
}

type Session = Client<AgentProcess, TerminalUi>;

/// Environment the MCP server needs to start subagents. gemini-cli strips
/// secrets from what MCP servers inherit, so these are handed over by name.
const PASSED_ON: [&str; 14] = [
    "GEMINI_CLI_HOME",
    "GEMINI_API_KEY",
    "GOOGLE_API_KEY",
    "GOOGLE_APPLICATION_CREDENTIALS",
    "GOOGLE_CLOUD_PROJECT",
    "GOOGLE_CLOUD_LOCATION",
    "GOOGLE_GENAI_USE_VERTEXAI",
    "GOOGLE_GEMINI_BASE_URL",
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "NO_PROXY",
    "https_proxy",
    "NODE_EXTRA_CA_CERTS",
    "XDG_STATE_HOME",
];

fn delegate_server(options: &Options, workspace: &Path) -> io::Result<McpServer> {
    let text = |path: &Path| path.display().to_string();
    let mut args = vec!["mcp".to_string(), "--cwd".into(), text(workspace)];
    args.extend(["--agent-path".into(), options.agent.clone()]);
    if let Some(model) = &options.model {
        args.extend(["--model".into(), model.clone()]);
    }
    args.extend(["--check-file".into(), text(&check_file())]);
    if !options.subagents {
        args.push("--no-subagents".into());
    }
    let env = PASSED_ON
        .iter()
        .filter_map(|name| Some((name.to_string(), std::env::var(name).ok()?)))
        .collect();
    Ok(McpServer {
        // Unlike any server in the user's settings, so only ours is trusted.
        name: format!("gemini-rs-{}", std::process::id()),
        command: text(&std::env::current_exe()?),
        args,
        env,
    })
}

/// Removes the check file however the run ends.
struct CheckFile;

impl Drop for CheckFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(check_file());
    }
}

fn check_file() -> PathBuf {
    state::dir().join(format!("check-{}", std::process::id()))
}

/// Tells the MCP server which command `check` runs from now on.
fn set_check(command: Option<&str>) {
    let written = std::fs::create_dir_all(state::dir())
        .and_then(|()| std::fs::write(check_file(), command.unwrap_or_default()));
    if let Err(e) = written {
        eprintln!("gemini-rs: the model cannot run the check itself: {e}");
    }
}

fn permissions(workspace: &Path) -> io::Result<Permissions> {
    let rules = Permissions::load(&permissions::user_file(), workspace)?;
    if rules.ignored_allow {
        eprintln!(
            "gemini-rs: \"allow\" in {} is ignored; only your own file may allow",
            permissions::PROJECT_FILE
        );
    }
    Ok(rules)
}

/// The MCP server side of our tools.
fn serve(options: &Options, workspace: &Path) -> io::Result<()> {
    let work = |tasks: &[String]| {
        std::thread::scope(|scope| {
            let running: Vec<_> = tasks
                .iter()
                .map(|task| {
                    scope.spawn(move || {
                        let model = options.model.as_deref();
                        subagent::ask(&options.agent, workspace, model, task, &INTERRUPTS)
                    })
                })
                .collect();
            running
                .into_iter()
                .map(|r| {
                    r.join()
                        .unwrap_or_else(|_| Err(io::Error::other("subagent panicked")))
                })
                .collect()
        })
    };
    let input = io::BufReader::new(io::stdin());
    let check = || {
        let command = match &options.check_file {
            Some(file) => std::fs::read_to_string(file).unwrap_or_default(),
            None => String::new(),
        };
        match command.trim() {
            "" => Ok(None),
            command => verify::run(command, workspace, &INTERRUPTS).map(Some),
        }
    };
    let tools = mcp::Tools {
        delegate: options.subagents.then_some(&work),
        check: &check,
    };
    mcp::serve(input, io::stdout().lock(), &INTERRUPTS, &tools)
}

/// `restart` is the session to come back to after losing the agent.
fn connect(options: &Options, workspace: &Path, restart: Option<&str>) -> io::Result<Session> {
    let restarting = restart.is_some();
    let agent = AgentProcess::spawn(&options.agent, workspace, options.verbose)?;
    let mut client = Client::new(agent, TerminalUi::default(), workspace.to_path_buf());
    client.interrupts = &INTERRUPTS;
    if options.rules {
        client.preamble = rules::guidance(workspace, &rules::home());
    }
    client.permissions = permissions(workspace)?;
    client.mcp = Some(delegate_server(options, workspace)?);
    eprintln!("gemini-rs: connecting to {} ...", options.agent);
    client.start().map_err(|e| {
        let hint = "common causes: not signed in (run the official `gemini` once), \
                    an invalid gemini settings file, or a gemini build whose ACP mode \
                    does not answer (try another with --agent-path)";
        io::Error::new(e.kind(), format!("{e}\n{hint}"))
    })?;
    let resume = match restart.or(options.resume.as_deref()) {
        Some(id) => Some(id.to_string()),
        None if options.continue_last => Some(
            state::last_session(&state::dir(), workspace)
                .ok_or_else(|| io::Error::other("no earlier session in this workspace"))?,
        ),
        None => None,
    };
    if let Some(id) = &resume {
        // After a restart the history is already on the screen.
        client.ui.muted = restarting;
        client.resume(id)?;
        client.ui.muted = false;
        client.ui.finish();
    }
    if let Some(model) = &options.model {
        client.set_model(model)?;
    }
    if options.plan {
        client.set_mode("plan")?;
    }
    Ok(client)
}

/// Returns false if the turn was cancelled or its check did not pass.
fn turn(client: &mut Session, text: &str, check: Option<&str>, retries: u32) -> io::Result<bool> {
    // The line editor installs its own SIGINT handler, so ours goes back first.
    process::catch_interrupts();
    INTERRUPTS.store(0, Ordering::SeqCst);
    let workspace = client.workspace.clone();
    let mut run_check = check.map(|command| move || verify::run(command, &workspace, &INTERRUPTS));
    let check = run_check
        .as_mut()
        .map(|c| c as &mut dyn FnMut() -> io::Result<verify::Check>);
    let result = verify::prompt_verified(client, text, check, retries);
    client.ui.finish();
    // Saved even after a failed turn, so that `-c` comes back to this session.
    if let Err(e) = state::save_session(&state::dir(), &client.workspace, &client.info.session) {
        eprintln!("gemini-rs: cannot remember the session: {e}");
    }
    let result = result?;
    if result.stop != "end_turn" {
        eprintln!("[gemini-rs] turn stopped: {}", result.stop);
    }
    match result.verified {
        Some(true) => eprintln!("[gemini-rs] verification passed"),
        Some(false) => eprintln!("[gemini-rs] verification FAILED"),
        None => {}
    }
    Ok(result.stop == "end_turn" && result.verified != Some(false))
}

fn usage(client: &Session) -> String {
    let mut parts = vec![format!("model {}", client.info.model)];
    if let Some((input, output)) = client.info.tokens {
        parts.push(format!("last turn {input} in / {output} out"));
    }
    if let Some((used, size)) = client.info.context.filter(|(_, size)| *size > 0) {
        parts.push(format!(
            "context {:.1}% of {size}",
            used as f64 * 100.0 / size as f64
        ));
    }
    parts.join(", ")
}

/// Returns false if any task failed.
fn parallel(
    options: &Options,
    workspace: &Path,
    file: &Path,
    check: Option<&str>,
    model: Option<String>,
    plan: bool,
) -> io::Result<bool> {
    let tasks: Vec<String> = std::fs::read_to_string(workspace.join(file))?
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .map(String::from)
        .collect();
    process::catch_interrupts();
    INTERRUPTS.store(0, Ordering::SeqCst);
    eprintln!(
        "gemini-rs: {} tasks from the last commit; uncommitted changes are not included",
        tasks.len()
    );
    let reports = parallel::run(&Parallel {
        repo: workspace.to_path_buf(),
        tasks,
        jobs: options.jobs,
        agent: options.agent.clone(),
        verify: check.map(String::from),
        rules: options.rules,
        model,
        plan,
        permissions: permissions(workspace)?,
        root: state::dir().join("worktrees"),
    })?;
    let mut success = true;
    for report in &reports {
        println!("\n* {}", sanitize(&report.task));
        if let Some(tree) = &report.worktree {
            println!("  branch {}, worktree {}", report.branch, tree.display());
            println!("  changed: {}", sanitize(&report.changed.join(", ")));
        } else {
            println!("  no changes");
        }
        if let Some(passed) = report.verified {
            println!(
                "  verification {}",
                if passed { "passed" } else { "FAILED" }
            );
        }
        if let Some(error) = &report.error {
            println!("  error: {}", sanitize(error));
        }
        success &= report.error.is_none() && report.verified != Some(false);
    }
    Ok(success)
}

/// Largest diff handed to the reviewer.
const REVIEW_LIMIT: usize = 60_000;

/// What the last turn that changed files started and ended with.
type Change = (snapshot::Snapshot, snapshot::Snapshot);

/// Runs a turn and remembers what it changed, even if it failed half way.
fn tracked_turn(
    client: &mut Session,
    text: &str,
    check: Option<&str>,
    retries: u32,
    last: &mut Option<Change>,
) -> io::Result<()> {
    let workspace = client.workspace.clone();
    let before = snapshot::take(&workspace).ok();
    let result = turn(client, text, check, retries);
    if let (Some(before), Ok(after)) = (before, snapshot::take(&workspace))
        && before != after
    {
        eprintln!("[gemini-rs] files changed: /diff to see them, /undo to revert");
        *last = Some((before, after));
    }
    result.map(drop)
}

/// Has a session that has not seen this conversation review the uncommitted
/// changes. Returns what it said.
fn review(
    options: &Options,
    workspace: &Path,
    model: Option<&str>,
    focus: Option<&str>,
) -> io::Result<Option<String>> {
    let now = snapshot::take(workspace)?;
    let (mut diff, omitted) = snapshot::review_diff(workspace, &snapshot::head(workspace)?, &now)?;
    if !omitted.is_empty() {
        eprintln!(
            "gemini-rs: not sent for review: {}",
            sanitize(&omitted.join(", "))
        );
    }
    if diff.is_empty() {
        eprintln!("gemini-rs: nothing uncommitted to review");
        return Ok(None);
    }
    if let Some((end, _)) = diff.char_indices().nth(REVIEW_LIMIT) {
        diff.truncate(end);
        diff.push_str("\n(diff cut off here; read the files for the rest)\n");
        eprintln!("gemini-rs: the diff is long, only its start is sent");
    }
    process::catch_interrupts();
    INTERRUPTS.store(0, Ordering::SeqCst);
    eprintln!("gemini-rs: reviewing in a separate session ...");
    let agent = AgentProcess::spawn(&options.agent, workspace, options.verbose)?;
    let mut reviewer = Client::new(agent, TerminalUi::reviewer(), workspace.to_path_buf());
    reviewer.interrupts = &INTERRUPTS;
    reviewer.start()?;
    reviewer.set_mode("plan")?;
    if let Some(model) = model {
        reviewer.set_model(model)?;
    }
    let focus = focus.map_or(String::new(), |f| {
        format!("Pay particular attention to: {f}\n")
    });
    let stop = reviewer.prompt(&format!(
        "Review the change below. You did not write it. Read the surrounding code \
         as needed; change nothing. Report only real defects: bugs, unhandled \
         failures, broken compatibility, missing tests. Give file and line and a \
         concrete failing case for each, most severe first. If there are none, say \
         so.\n{focus}\n```diff\n{diff}\n```"
    ));
    reviewer.ui.finish();
    let stop = stop?;
    if stop != "end_turn" {
        eprintln!("[gemini-rs] review stopped: {stop}");
        return Ok(None);
    }
    Ok(Some(reviewer.ui.take_answer()))
}

/// Notes that Shift+Tab was pressed and what had been typed by then.
#[derive(Clone, Default)]
struct BackTab(Arc<Mutex<Option<(String, usize)>>>);

impl ConditionalEventHandler for BackTab {
    fn handle(&self, _: &Event, _: RepeatCount, _: bool, context: &EventContext) -> Option<Cmd> {
        let (before, after) = context.line().split_at(context.pos());
        let mut pressed = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        *pressed = Some((format!("{before}{after}"), before.len()));
        // The only way out of the line editor that lets the prompt change.
        Some(Cmd::Interrupt)
    }
}

enum Typed {
    Command(String),
    /// Shift+Tab: change the permissions, then carry on with the same line.
    Cycle,
}

/// A command being typed, which survives a change of permissions.
#[derive(Default)]
struct Draft {
    /// Earlier lines that ended in a backslash.
    text: String,
    /// The unfinished line and where the cursor was.
    line: (String, usize),
}

/// Reads one command, joining lines that end in a backslash. `None` at the end
/// of input.
fn read_command(
    editor: &mut Option<DefaultEditor>,
    back_tab: &BackTab,
    access: Access,
    draft: &mut Draft,
) -> io::Result<Option<Typed>> {
    let mode = match access {
        Access::Default => "",
        access => access.name(),
    };
    loop {
        let prompt = if draft.text.is_empty() {
            format!("{mode}> ")
        } else {
            ". ".to_string()
        };
        let line = match editor {
            Some(editor) => match editor.readline_with_initial(&prompt, {
                let (line, cursor) = &draft.line;
                (&line[..*cursor], &line[*cursor..])
            }) {
                Ok(line) => {
                    draft.line = Default::default();
                    line
                }
                Err(ReadlineError::Interrupted) => {
                    let mut pressed = back_tab.0.lock().unwrap_or_else(PoisonError::into_inner);
                    if let Some(line) = pressed.take() {
                        draft.line = line;
                        // Draw the next prompt over this one.
                        eprint!("\x1b[1A\r\x1b[J");
                        return Ok(Some(Typed::Cycle));
                    }
                    eprintln!("(Ctrl-D or /quit to leave)");
                    *draft = Draft::default();
                    return Ok(Some(Typed::Command(String::new())));
                }
                Err(ReadlineError::Eof) => return Ok(None),
                Err(e) => return Err(io::Error::other(e)),
            },
            None => {
                let mut line = String::new();
                if io::stdin().lock().read_line(&mut line)? == 0 {
                    return Ok(None);
                }
                line.trim_end_matches(['\r', '\n']).to_string()
            }
        };
        match line.strip_suffix('\\') {
            Some(head) => {
                draft.text.push_str(head);
                draft.text.push('\n');
            }
            None => {
                let text = std::mem::take(&mut draft.text) + &line;
                if let Some(editor) = editor {
                    let _ = editor.add_history_entry(&text);
                }
                return Ok(Some(Typed::Command(text)));
            }
        }
    }
}

/// Starts the agent again on the same session, in the same model and mode.
fn reconnect(options: &Options, client: &mut Session) -> io::Result<()> {
    let workspace = client.workspace.clone();
    let mut new = connect(options, &workspace, Some(&client.info.session))?;
    if let Some(model) = &client.info.chosen_model {
        new.set_model(model)?;
    }
    new.set_access(client.info.access)?;
    new.info.changes = client.info.changes;
    new.notes = std::mem::take(&mut client.notes);
    new.notes.push(
        "The agent stopped unexpectedly and was restarted. Your last actions may be \
         incomplete; check before repeating them."
            .into(),
    );
    *client = new;
    Ok(())
}

fn repl(options: &Options, client: &mut Session) -> io::Result<()> {
    let history = state::dir().join("history");
    let mut editor = io::stdin()
        .is_terminal()
        .then(|| DefaultEditor::new().map_err(io::Error::other))
        .transpose()?;
    let back_tab = BackTab::default();
    if let Some(editor) = &mut editor {
        let _ = editor.load_history(&history);
        editor.bind_sequence(
            KeyEvent(KeyCode::BackTab, Modifiers::NONE),
            EventHandler::Conditional(Box::new(back_tab.clone())),
        );
    }
    let mut draft = Draft::default();
    let mut check = options.verify.clone();
    eprintln!("gemini-rs: /help for commands");
    if check.is_none()
        && let Some(command) = rules::suggested_check(&client.workspace)
    {
        eprintln!("gemini-rs: `/verify {command}` would check each change");
    }
    let mut last: Option<Change> = None;
    let mut findings: Option<String> = None;
    while let Some(typed) = read_command(&mut editor, &back_tab, client.info.access, &mut draft)? {
        INTERRUPTS.store(0, Ordering::SeqCst);
        let command = match typed {
            Typed::Command(line) => commands::parse(&line),
            Typed::Cycle => Command::Mode(client.info.access.next().name()),
        };
        let outcome = match command {
            Command::Empty => Ok(()),
            Command::Quit => break,
            Command::Help => {
                eprintln!("{HELP}");
                for (name, description) in client.info.commands.iter().filter(|c| c.0 != "help") {
                    eprintln!("/{:<18} {}", sanitize(name), sanitize(description));
                }
                Ok(())
            }
            Command::Model(None) => {
                eprintln!("current: {}", sanitize(&client.info.model));
                eprintln!("available: {}", sanitize(&client.info.models.join(", ")));
                Ok(())
            }
            Command::Model(Some(model)) => client.set_model(&model),
            Command::Mode(mode) => {
                let access = Access::from_name(mode).expect("commands name real modes");
                client.set_access(access).inspect(|()| {
                    if access == Access::Auto {
                        eprintln!("gemini-rs: auto runs commands without asking; /default to stop");
                    }
                })
            }
            Command::Verify(command) => {
                check = command;
                set_check(check.as_deref());
                eprintln!("verify: {}", check.as_deref().unwrap_or("off"));
                Ok(())
            }
            Command::Usage => {
                eprintln!("{}", sanitize(&usage(client)));
                Ok(())
            }
            Command::Parallel(Some(file)) => {
                let workspace = client.workspace.clone();
                let model = client.info.chosen_model.clone();
                let file = Path::new(&file);
                parallel(
                    options,
                    &workspace,
                    file,
                    check.as_deref(),
                    model,
                    client.info.plan,
                )
                .map(drop)
            }
            Command::Parallel(None) => {
                eprintln!("/parallel needs a file with one task per line");
                Ok(())
            }
            Command::Diff => match &last {
                Some((before, after)) => snapshot::diff(&client.workspace, before, after)
                    .map(|diff| eprint!("{}", sanitize(&diff))),
                None => {
                    eprintln!("no changes to show (needs a git workspace)");
                    Ok(())
                }
            },
            Command::Undo => match &last {
                Some((before, after)) => {
                    snapshot::restore(&client.workspace, before, after).map(|files| {
                        let files = files.join(", ");
                        eprintln!("restored: {}", sanitize(&files));
                        client
                            .notes
                            .push(format!("The user reverted your last changes to: {files}"));
                        last = None;
                    })
                }
                None => {
                    eprintln!("nothing to undo (needs a git workspace)");
                    Ok(())
                }
            },
            Command::Review(focus) => {
                let model = client.info.chosen_model.as_deref();
                review(options, &client.workspace, model, focus.as_deref()).map(|answer| {
                    if answer.is_some() {
                        eprintln!("[gemini-rs] /fix sends these findings to this session");
                    }
                    findings = answer;
                })
            }
            Command::Fix => match findings.take() {
                Some(review) => tracked_turn(
                    client,
                    &format!(
                        "A reviewer who did not write the change reported the following. \
                         Check each point against the code, fix the ones that are real and \
                         say why you reject the others.\n\n{review}"
                    ),
                    check.as_deref(),
                    options.retries,
                    &mut last,
                ),
                None => {
                    eprintln!("run /review first");
                    Ok(())
                }
            },
            Command::Prompt(text) => {
                tracked_turn(client, &text, check.as_deref(), options.retries, &mut last)
            }
        };
        if let Err(e) = outcome {
            // A refused command leaves the session usable; a second Ctrl-C
            // does not, and a lost agent has to be started again.
            if e.kind() == io::ErrorKind::Interrupted {
                return Err(e);
            }
            eprintln!("gemini-rs: {}", sanitize(&e.to_string()));
            if e.kind() == io::ErrorKind::UnexpectedEof {
                eprintln!("gemini-rs: restarting the agent; the request was not completed");
                reconnect(options, client)?;
            }
        }
    }
    if let Some(editor) = &mut editor {
        let _ = std::fs::create_dir_all(state::dir());
        let _ = editor.save_history(&history);
    }
    Ok(())
}

/// Returns false if the work itself failed.
fn run(options: Options) -> io::Result<bool> {
    let workspace = options.cwd.canonicalize()?;
    process::catch_interrupts();
    if let Some(file) = options.parallel.clone() {
        let file = std::env::current_dir()?.join(file);
        let check = options.verify.as_deref();
        let model = options.model.clone();
        return parallel(&options, &workspace, &file, check, model, options.plan);
    }
    let _check = CheckFile;
    set_check(options.verify.as_deref());
    let mut client = connect(&options, &workspace, None)?;
    if let Some(prompt) = &options.prompt {
        return turn(
            &mut client,
            prompt,
            options.verify.as_deref(),
            options.retries,
        );
    }
    repl(&options, &mut client).map(|()| true)
}

fn main() -> ExitCode {
    let mut args = std::env::args().skip(1).peekable();
    let mcp = args.next_if(|a| a == "mcp").is_some();
    let options = match parse(args) {
        Ok(Some(options)) => options,
        Ok(None) => return ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("{message}\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    let done = if mcp {
        options
            .cwd
            .canonicalize()
            .and_then(|workspace| serve(&options, &workspace))
            .map(|()| true)
    } else {
        run(options)
    };
    match done {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::FAILURE,
        Err(error) => {
            eprintln!("gemini-rs: {}", sanitize(&error.to_string()));
            ExitCode::FAILURE
        }
    }
}
