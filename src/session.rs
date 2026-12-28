//! Starting gemini-cli so that it uses gemini-rs's tools.
use crate::client::{Client, Ui};
use crate::mcp::{self, Delegate, Endpoint};
use crate::process::AgentProcess;
use crate::rules;
use crate::sandbox;
use crate::subagent;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicUsize;

/// gemini-cli's built-in tools that gemini-rs replaces or cannot serve. Web
/// search, web fetch, todos, skills and the user's MCP servers stay.
pub const REPLACED: &str = r#"[[rule]]
toolName = ["read_file", "read_many_files", "list_directory", "glob", "grep_search",
  "replace", "write_file", "run_shell_command", "list_background_processes",
  "read_background_output", "invoke_agent", "enter_plan_mode", "exit_plan_mode",
  "update_topic", "ask_user", "save_memory", "complete_task"]
decision = "deny"
priority = 999
"#;

/// How sessions are started; the same for the main one and its helpers.
#[derive(Debug, Clone)]
pub struct Setup {
    pub agent: String,
    pub verbose: bool,
    /// Replace gemini-cli's file and command tools and its system prompt.
    pub own_tools: bool,
    pub rules: bool,
    pub delegate: bool,
    pub model: Option<String>,
    /// What gemini-cli is started with when no model was asked for.
    pub default_model: Option<String>,
}

pub type Session<U> = Client<AgentProcess, U>;

pub(crate) fn delegate(
    setup: Setup,
    workspace: PathBuf,
    interrupts: &'static AtomicUsize,
) -> Box<Delegate> {
    Box::new(move |tasks| {
        std::thread::scope(|scope| {
            let running: Vec<_> = tasks
                .iter()
                .map(|task| {
                    let (setup, workspace) = (&setup, &workspace);
                    scope.spawn(move || subagent::ask(setup, workspace, task, interrupts))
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
    })
}

fn spawn<U: Ui>(
    setup: &Setup,
    workspace: &Path,
    ui: U,
    interrupts: &'static AtomicUsize,
) -> io::Result<Session<U>> {
    let endpoint = Endpoint::open()?;
    let (mut args, mut env) = (Vec::new(), Vec::new());
    if std::env::var_os("GEMINI_API_HEADERS_TIMEOUT_MS").is_none() {
        env.push((
            "GEMINI_API_HEADERS_TIMEOUT_MS".to_string(),
            "30000".to_string(),
        ));
    }
    let home = rules::home();
    let mut warning = None;
    if setup.own_tools {
        let policy = endpoint.directory().join("tools.toml");
        std::fs::write(&policy, REPLACED)?;
        let prompt = endpoint.directory().join("system.md");
        let system = rules::system_prompt(workspace, &home, mcp::SERVER, setup.rules)?;
        warning = system.warning;
        std::fs::write(&prompt, system.text)?;
        env.push(("GEMINI_SYSTEM_MD".to_string(), prompt.display().to_string()));
        args.extend(["--policy".to_string(), policy.display().to_string()]);
        // Naming any policy replaces the user's own folder, so name that too.
        let own = home.join(".gemini/policies");
        if own.is_dir() {
            args.extend(["--policy".to_string(), own.display().to_string()]);
        }
    }
    if let Some(model) = &setup.default_model {
        args.extend(["--model".to_string(), model.clone()]);
    }
    let agent = AgentProcess::spawn_with(&setup.agent, workspace, setup.verbose, &args, &env)?;
    let mut client = Client::new(agent, ui, workspace.to_path_buf());
    if let Some(warning) = warning {
        client.ui.notice(&warning);
    }
    client.interrupts = interrupts;
    client.files = setup.own_tools;
    client.instructions = setup.own_tools && setup.rules;
    if !setup.own_tools && setup.rules {
        client.preamble = rules::guidance(workspace, &home);
    }
    if setup.delegate {
        let helpers = Setup {
            delegate: false,
            ..setup.clone()
        };
        client.delegate = Some(delegate(helpers, workspace.to_path_buf(), interrupts));
    }
    client.tools = Some(endpoint);
    client.start()?;
    Ok(client)
}

/// Starts a session. If gemini-cli does not load MCP servers here (an untrusted
/// folder, or turned off by an administrator), falls back to its own tools.
pub fn open<U: Ui>(
    setup: &Setup,
    workspace: &Path,
    ui: impl Fn() -> U,
    interrupts: &'static AtomicUsize,
) -> io::Result<Session<U>> {
    let mut client = spawn(setup, workspace, ui(), interrupts)?;
    let loaded = client.tools.as_ref().is_some_and(|t| t.listed);
    if setup.own_tools && !loaded {
        if sandbox::enabled() {
            return Err(io::Error::other(
                "gemini did not load gemini-rs's tools, and its own are not sandboxed",
            ));
        }
        client.ui.notice(
            "gemini did not load gemini-rs's tools (untrusted folder, or MCP turned \
             off); using its built-in tools",
        );
        let fallback = Setup {
            own_tools: false,
            ..setup.clone()
        };
        drop(client);
        client = spawn(&fallback, workspace, ui(), interrupts)?;
    }
    if let Some(model) = &setup.model {
        client.set_model(model)?;
    }
    Ok(client)
}
