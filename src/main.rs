use gemini_rs::client::{Access, Client};
use gemini_rs::commands::{self, Command};
use gemini_rs::eval;
use gemini_rs::parallel::{self, Parallel};
use gemini_rs::permissions::{self, Permissions};
use gemini_rs::process::{self, AgentProcess, INTERRUPTS};
use gemini_rs::review;
use gemini_rs::rules;
use gemini_rs::sandbox;
use gemini_rs::session::{self, Setup};
use gemini_rs::statusline;
use gemini_rs::thinking::{self, Outcome};
use gemini_rs::turns::Journal;
use gemini_rs::ui::{TerminalUi, sanitize};
use gemini_rs::{doctor, mcp, native, snapshot, state, verify};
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
use std::time::Duration;

const USAGE: &str = "usage: gemini-rs [options]

On a terminal this is gemini-cli's own screen, with gemini-rs's tools for files
and commands. -p, --parallel and --classic use gemini-rs's own line interface.

  prompt                 print the system prompt for this directory; --default
                         prints ours, to start ~/.gemini-rs/system.md from
  doctor                 check that this gemini-cli still works with gemini-rs
                         (no sign-in or network; takes --agent-path)
  eval                   have a few checkable tasks done and say which passed,
                         to compare versions or models (needs sign-in; takes
                         --model, --agent-path, --keep, --no-rules, ...)
  diff, undo             show or revert what the last turn on the screen changed
                         (in gemini, type !gemini-rs undo; takes --cwd)
      --no-relay         let gemini read and write the terminal itself; the relay
                         holds an Enter that follows Korean text until gemini
                         has it, and draws the status line
      --no-statusline    keep gemini's footer as it is, without the bars for
                         context and quota
      --classic          gemini-rs's own line interface, with its / commands
      --remove-extension unregister the gemini extension gemini-rs added
  -p, --prompt <text>    run one turn and exit
      --cwd <dir>        workspace (default: current directory)
      --agent-path <p>   gemini-cli executable (default: gemini)
  -c, --continue         resume the last session of this workspace
      --resume <id>      resume a session
      --model <id>       choose a model (default: gemini-3.8-flash, unless
                         GEMINI_MODEL or gemini's settings name one)
      --thinking <l>     how hard gemini-3.8-flash thinks: low, medium (set the
                         first time), high, or default to take ours out; kept in
                         gemini's settings.json, so plain gemini too
      --plan             start in read-only plan mode
  -y, --yolo             run every call without asking; deny rules still hold
      --verify <cmd>     after a turn that changes something, this must pass
      --retries <n>      fixes to ask for when it fails (default: 3)
      --stall-timeout <s>
                         cancel a stalled turn after this many quiet seconds
                         (default: 120; 0 = off; footer warns after 90s)
      --stall-retries <n>
                         automatic retries after a stall cancel (default: 1;
                         0 = cancel only)
      --sandbox          run commands under bwrap: only the workspace and /tmp
                         can be written and there is no network; see
                         \"sandbox\" in permissions.json
      --no-rules         do not add gemini-rs's working rules
      --no-subagents     do not give the model the delegate tool
      --gemini-tools     keep gemini-cli's own tools and system prompt
      --on-edit <cmd>    run after each edit; the model sees a failure at once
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
    default_model: Option<String>,
    /// `--thinking`, to be written to gemini-cli's settings.
    thinking: Option<String>,
    plan: bool,
    /// Run without asking; the deny rules still hold.
    yolo: bool,
    verify: Option<String>,
    retries: u32,
    stall_timeout: Option<Duration>,
    stall_retries: u32,
    rules: bool,
    subagents: bool,
    parallel: Option<PathBuf>,
    jobs: usize,
    verbose: bool,
    own_tools: bool,
    on_edit: Option<String>,
    classic: bool,
    sandbox: bool,
    /// Pass typing on to gemini's screen ourselves.
    relay: bool,
    /// Paint gemini's footer over with bars.
    statusline: bool,
    remove_extension: bool,
    /// For `doctor`: the screen without a terminal, asking one thing.
    headless_screen: Option<String>,
    /// The same, with nothing allowed that is not allowed already.
    headless_ask: Option<String>,
    /// For `doctor`: the screen on its terminal, asking one thing at once.
    screen_prompt: Option<String>,
}

fn parse(mut args: impl Iterator<Item = String>) -> Result<Option<Options>, String> {
    let mut options = Options {
        prompt: None,
        cwd: PathBuf::from("."),
        agent: "gemini".into(),
        resume: None,
        continue_last: false,
        model: None,
        default_model: None,
        thinking: None,
        plan: false,
        yolo: false,
        verify: None,
        retries: 3,
        stall_timeout: Some(Duration::from_secs(120)),
        stall_retries: 1,
        rules: true,
        subagents: true,
        parallel: None,
        jobs: 3,
        verbose: false,
        own_tools: true,
        on_edit: None,
        classic: false,
        sandbox: false,
        relay: true,
        statusline: true,
        remove_extension: false,
        headless_screen: None,
        headless_ask: None,
        screen_prompt: None,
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
            "--thinking" => options.thinking = Some(value()?),
            "--plan" => options.plan = true,
            "-y" | "--yolo" => options.yolo = true,
            "--verify" => options.verify = Some(value()?),
            "--retries" => options.retries = number(value()?)?,
            "--stall-timeout" => {
                let secs: u64 = value()?
                    .parse()
                    .map_err(|_| "not a number for --stall-timeout".to_string())?;
                options.stall_timeout = (secs > 0).then(|| Duration::from_secs(secs));
            }
            "--stall-retries" => options.stall_retries = number(value()?)?,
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
            "--gemini-tools" => options.own_tools = false,
            "--classic" => options.classic = true,
            "--sandbox" => options.sandbox = true,
            "--no-relay" => options.relay = false,
            "--no-statusline" => options.statusline = false,
            "--remove-extension" => options.remove_extension = true,
            "--headless-screen" => options.headless_screen = Some(value()?),
            "--headless-ask" => options.headless_ask = Some(value()?),
            "--screen-prompt" => options.screen_prompt = Some(value()?),
            "--on-edit" => options.on_edit = Some(value()?),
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
    if options.yolo && options.plan {
        return Err("-y cannot be combined with --plan".into());
    }
    // Its tasks ask nobody, and do not take over the modes that run unasked.
    if options.yolo && options.parallel.is_some() {
        return Err("-y cannot be combined with --parallel".into());
    }
    Ok(Some(options))
}

type Session = Client<AgentProcess, TerminalUi>;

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

fn setup(options: &Options, model: Option<String>) -> Setup {
    Setup {
        agent: options.agent.clone(),
        verbose: options.verbose,
        own_tools: options.own_tools,
        rules: options.rules,
        delegate: options.subagents,
        model,
        default_model: options.default_model.clone(),
    }
}

/// `restart` is the session to come back to after losing the agent.
fn connect(options: &Options, workspace: &Path, restart: Option<&str>) -> io::Result<Session> {
    let restarting = restart.is_some();
    eprintln!("gemini-rs: connecting to {} ...", options.agent);
    let setup = setup(options, None);
    let opened = session::open(&setup, workspace, TerminalUi::default, &INTERRUPTS);
    let mut client = opened.map_err(|e| {
        let hint = "common causes: not signed in (run the official `gemini` once), \
                    an invalid gemini settings file, or a gemini build whose ACP mode \
                    does not answer (try another with --agent-path)";
        io::Error::new(e.kind(), format!("{e}\n{hint}"))
    })?;
    client.permissions = permissions(workspace)?;
    client.check = options.verify.clone();
    client.on_edit = options.on_edit.clone();
    client.stall_timeout = options.stall_timeout;
    client.stall_retries = options.stall_retries;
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
        default_model: options.default_model.clone(),
        plan,
        own_tools: options.own_tools,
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
    let Some(request) = review::request(workspace, focus)? else {
        eprintln!("gemini-rs: nothing uncommitted to review");
        return Ok(None);
    };
    for note in &request.notes {
        eprintln!("gemini-rs: {}", sanitize(note));
    }
    process::catch_interrupts();
    INTERRUPTS.store(0, Ordering::SeqCst);
    eprintln!("gemini-rs: reviewing in a separate session ...");
    let setup = Setup {
        delegate: false,
        ..setup(options, model.map(String::from))
    };
    let mut reviewer = session::open(&setup, workspace, TerminalUi::reviewer, &INTERRUPTS)?;
    reviewer.set_mode("plan")?;
    let stop = reviewer.prompt(&request.prompt);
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
    new.check = client.check.clone();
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
/// gemini-cli's own screen with our tools.
fn screen(options: &Options, workspace: &Path) -> io::Result<bool> {
    let mut args = Vec::new();
    if let Some(id) = &options.resume {
        args.extend(["--resume".to_string(), id.clone()]);
    } else if options.continue_last {
        args.extend(["--resume".to_string(), "latest".to_string()]);
    }
    if options.plan {
        args.extend(["--approval-mode".to_string(), "plan".to_string()]);
    }
    if options.yolo && options.headless_screen.is_none() {
        args.extend(["--approval-mode", "yolo"].map(String::from));
    }
    if let Some(prompt) = &options.headless_screen {
        // Everything allowed, so that every tool is declared to the model.
        args.extend(["-p", prompt, "--approval-mode", "yolo"].map(String::from));
    }
    if let Some(prompt) = &options.headless_ask {
        args.extend(["-p", prompt].map(String::from));
    }
    if let Some(prompt) = &options.screen_prompt {
        args.extend(["-i", prompt].map(String::from));
    }
    let permissions = permissions(workspace)?;
    let setup = setup(options, options.model.clone());
    let statusline = options.statusline && options.relay;
    if statusline && io::stdin().is_terminal() && io::stdout().is_terminal() {
        footer();
    }
    native::run(
        &setup,
        workspace,
        &args,
        options.relay,
        statusline,
        |host| {
            host.set_check(options.verify.clone());
            host.set_on_edit(options.on_edit.clone());
            host.set_verify(options.verify.clone(), options.retries);
            host.set_yolo(options.yolo);
            host.set_permissions(permissions);
            host.set_stall_timeout(options.stall_timeout);
            host.set_stall_retries(options.stall_retries);
        },
    )
}

/// Has gemini's footer show what the bars are drawn from, the first time.
fn footer() {
    match statusline::first_run(&rules::home(), &state::dir()) {
        Ok(Outcome::Nothing) => {}
        Ok(Outcome::Added) => eprintln!(
            "gemini-rs: gemini's footer now shows the context and the quota (ui.footer in \
             ~/.gemini/settings.json, so in plain gemini too)"
        ),
        Ok(Outcome::Manual(snippet)) => eprintln!(
            "gemini-rs: ~/.gemini/settings.json cannot be rewritten without losing its \
             comments. For the context and quota bars, merge this into it:\n{snippet}"
        ),
        // Not worth keeping the user from working.
        Err(e) => eprintln!(
            "gemini-rs: the footer was not set up: {}",
            sanitize(&e.to_string())
        ),
    }
}

/// Turns the sandbox on, if the command line or the user's file asks for it.
fn sandbox(options: &Options, workspace: &Path) -> io::Result<()> {
    let file = Permissions::load(&permissions::user_file(), workspace)?.sandbox;
    let Some(mut settings) = file.or_else(|| options.sandbox.then(Default::default)) else {
        return Ok(());
    };
    if !options.own_tools {
        return Err(io::Error::other(
            "the sandbox holds only gemini-rs's commands, so it cannot go with --gemini-tools",
        ));
    }
    if options.parallel.is_some() {
        // Where the tasks of --parallel work.
        let worktrees = state::dir().join("worktrees");
        std::fs::create_dir_all(&worktrees)?;
        settings.writable.push(worktrees);
    }
    let network = if settings.network { "with" } else { "without" };
    sandbox::enable(settings, workspace)?;
    eprintln!("gemini-rs: commands run sandboxed, {network} network");
    Ok(())
}

fn run(mut options: Options) -> io::Result<bool> {
    if options.remove_extension {
        native::remove_extension(&options.agent)?;
        println!("the gemini-rs extension was removed");
        return Ok(true);
    }
    thinking_level(options.thinking.as_deref())?;
    let workspace = options.cwd.canonicalize()?;
    // Ours to start with, unless a model has been chosen somewhere.
    if std::env::var_os("GEMINI_MODEL").is_none()
        && !thinking::model_chosen(&rules::home(), &workspace)
    {
        options.default_model = Some(thinking::MODEL.to_string());
    }
    sandbox(&options, &workspace)?;
    process::catch_interrupts();
    let terminal = io::stdin().is_terminal() && io::stdout().is_terminal();
    let on_screen =
        terminal && !options.classic && options.prompt.is_none() && options.parallel.is_none();
    if on_screen || options.headless_screen.is_some() || options.headless_ask.is_some() {
        return screen(&options, &workspace);
    }
    if let Some(file) = options.parallel.clone() {
        let file = std::env::current_dir()?.join(file);
        let check = options.verify.as_deref();
        let model = options.model.clone();
        return parallel(&options, &workspace, &file, check, model, options.plan);
    }
    let mut client = connect(&options, &workspace, None)?;
    if options.yolo {
        client.set_access(Access::Auto)?;
        eprintln!("gemini-rs: {}", Access::Auto.name());
    }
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

/// `diff` and `undo`: the last turn on gemini-cli's screen that changed files.
fn last_turn(command: &str, args: impl Iterator<Item = String>) -> ExitCode {
    let workspace = match parse(args) {
        Ok(Some(options)) => options.cwd,
        Ok(None) => return ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("{message}\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    let undo = command == "undo";
    let result = workspace.canonicalize().and_then(|workspace| {
        let dir = state::dir();
        let journal = Journal {
            dir: &dir,
            workspace: &workspace,
        };
        let found = if undo {
            journal.undo_last()?.map(|files| {
                println!("restored: {}", sanitize(&files));
            })
        } else {
            journal
                .diff_last()?
                .map(|diff| print!("{}", sanitize(&diff)))
        };
        if found.is_none() {
            eprintln!("gemini-rs: nothing to {command} here (needs a git workspace)");
        }
        Ok(found.is_some())
    });
    match result {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::FAILURE,
        Err(error) => {
            eprintln!("gemini-rs: {}", sanitize(&error.to_string()));
            ExitCode::FAILURE
        }
    }
}

/// Sets how hard the model thinks: as asked, or MEDIUM the first time.
fn thinking_level(asked: Option<&str>) -> io::Result<()> {
    let (home, state) = (rules::home(), state::dir());
    if let Some(level) = asked {
        return thinking::set(&home, &state, (level != "default").then_some(level));
    }
    match thinking::first_run(&home, &state) {
        Ok(Outcome::Nothing) => {}
        Ok(Outcome::Added) => eprintln!(
            "gemini-rs: {} now thinks at MEDIUM (set in ~/.gemini/settings.json, so in \
             plain gemini too); --thinking default takes it out",
            thinking::MODEL
        ),
        Ok(Outcome::Manual(snippet)) => eprintln!(
            "gemini-rs: ~/.gemini/settings.json cannot be rewritten without losing its \
             comments. To have {} think at MEDIUM, merge this into it:\n{snippet}",
            thinking::MODEL
        ),
        // Not worth keeping the user from working.
        Err(e) => eprintln!(
            "gemini-rs: the thinking level was not set: {}",
            sanitize(&e.to_string())
        ),
    }
    Ok(())
}

/// `prompt`: what the model is told, or what ours says before it is filled in.
fn prompt(args: impl Iterator<Item = String>) -> ExitCode {
    let (default, args): (Vec<_>, Vec<_>) = args.partition(|a| a == "--default");
    let options = match parse(args.into_iter()) {
        Ok(Some(options)) => options,
        Ok(None) => return ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("{message}\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    if !default.is_empty() {
        print!("{}", rules::default_prompt());
        return ExitCode::SUCCESS;
    }
    let result = options.cwd.canonicalize().and_then(|workspace| {
        rules::system_prompt(&workspace, &rules::home(), "grs", options.rules)
    });
    match result {
        Ok(prompt) => {
            if let Some(warning) = prompt.warning {
                eprintln!("gemini-rs: {}", sanitize(&warning));
            }
            print!("{}", sanitize(&prompt.text));
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("gemini-rs: {}", sanitize(&error.to_string()));
            ExitCode::FAILURE
        }
    }
}

fn doctor(args: impl Iterator<Item = String>) -> ExitCode {
    let agent = match parse(args) {
        Ok(Some(options)) => options.agent,
        Ok(None) => return ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("{message}\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    process::catch_interrupts();
    match doctor::run(&agent) {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::FAILURE,
        Err(error) => {
            println!(
                "FAIL {}\nuse gemini-rs --gemini-tools",
                sanitize(&error.to_string())
            );
            ExitCode::FAILURE
        }
    }
}

/// `eval`: the options it takes are passed on to every run.
fn evaluate(mut args: impl Iterator<Item = String>) -> ExitCode {
    let (mut options, mut keep) = (Vec::new(), false);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--keep" => keep = true,
            "--no-rules" | "--no-subagents" | "--gemini-tools" => options.push(arg),
            "--model" | "--agent-path" => match args.next() {
                Some(value) => options.extend([arg, value]),
                None => {
                    eprintln!("{arg} needs a value");
                    return ExitCode::from(2);
                }
            },
            _ => {
                eprintln!("unknown argument: {arg}\n{USAGE}");
                return ExitCode::from(2);
            }
        }
    }
    process::catch_interrupts();
    match eval::run(&options, keep) {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::FAILURE,
        Err(error) => {
            eprintln!("gemini-rs: {}", sanitize(&error.to_string()));
            ExitCode::FAILURE
        }
    }
}

fn main() -> ExitCode {
    let mut args = std::env::args().skip(1).peekable();
    // Started by gemini-cli to reach our tools.
    if args.next_if(|a| a == "mcp-proxy").is_some() {
        // An ACP session names the socket; the extension passes it in the
        // environment, which gemini-cli may strip or leave unexpanded.
        let socket = args
            .next()
            .filter(|s| !s.is_empty() && !s.starts_with('$'))
            .map(PathBuf::from)
            .or_else(native::session_socket);
        return match mcp::proxy(socket.as_deref()) {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("gemini-rs mcp-proxy: {}", sanitize(&error.to_string()));
                ExitCode::FAILURE
            }
        };
    }
    // Run by gemini-cli around each turn.
    if args.next_if(|a| a == "hook").is_some() {
        native::hook();
        return ExitCode::SUCCESS;
    }
    if let Some(command) = args.next_if(|a| a == "undo" || a == "diff") {
        return last_turn(&command, args);
    }
    if args.next_if(|a| a == "prompt").is_some() {
        return prompt(args);
    }
    if args.next_if(|a| a == "doctor").is_some() {
        return doctor(args);
    }
    if args.next_if(|a| a == "eval").is_some() {
        return evaluate(args);
    }
    let options = match parse(args) {
        Ok(Some(options)) => options,
        Ok(None) => return ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("{message}\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    match run(options) {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::FAILURE,
        Err(error) => {
            eprintln!("gemini-rs: {}", sanitize(&error.to_string()));
            ExitCode::FAILURE
        }
    }
}
