//! gemini-cli's own screen, with gemini-rs's tools behind it. gemini-cli runs in
//! the foreground; the tools run here and reach it through an extension whose
//! server is `gemini-rs mcp-proxy`.
use crate::client::{Client, Transport, Ui};
use crate::mcp::Endpoint;
use crate::policy::ToolRequest;
use crate::process::{self, INTERRUPTS};
use crate::relay::{Relay, Watch};
use crate::rules;
use crate::sandbox;
use crate::session::{self, Setup};
use crate::settings;
use crate::state;
use crate::statusline::Look;
use crate::thinking;
use crate::turns;
use serde_json::{Value, json};
use std::ffi::OsStr;
use std::io::{self, BufRead, BufReader, IsTerminal, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::Duration;

/// gemini-cli's HTTP headers timeout env var; lower than its 60s default so
/// stalled initial connections fail fast unless the user configured it.
const HEADERS_TIMEOUT_ENV: &str = "GEMINI_API_HEADERS_TIMEOUT_MS";
const DEFAULT_HEADERS_TIMEOUT_MS: &str = "30000";

/// The extension, and the MCP server in it. The server is not named like the one
/// of an ACP session, which may load this extension too.
const EXTENSION: &str = "gemini-rs";
const SERVER: &str = "grs";
/// Tells the server in the extension where this run's tools are. Without it, as
/// in a gemini started by hand, it offers none.
pub const SOCKET: &str = "GEMINI_RS_SOCKET";

/// Said when gemini-cli used our tools but ran none of our hooks.
pub const NO_HOOKS: &str = "gemini-rs: gemini ran no hooks of gemini-rs, so `gemini-rs undo`, \
     --verify after turns and Esc stopping a command were off";

/// Whether a value from the environment looks like a real socket path rather
/// than an empty or unexpanded `$GEMINI_RS_SOCKET` placeholder.
fn usable_socket(value: &[u8]) -> bool {
    !value.is_empty() && !value.starts_with(b"$")
}

/// The socket of the session this process was started in. gemini-cli may strip
/// variables from what its hooks and MCP servers see, so look at the ones it
/// was started with.
pub fn session_socket() -> Option<PathBuf> {
    if let Some(socket) = std::env::var_os(SOCKET)
        && usable_socket(socket.as_bytes())
    {
        return Some(socket.into());
    }
    let mut process = std::os::unix::process::parent_id();
    // gemini-cli is a few shells and node processes up at most.
    for _ in 0..8 {
        if process <= 1 {
            break;
        }
        let environment = std::fs::read(format!("/proc/{process}/environ")).ok()?;
        let prefix = format!("{SOCKET}=");
        if let Some(value) = environment
            .split(|byte| *byte == 0)
            .find_map(|entry| entry.strip_prefix(prefix.as_bytes()))
            .filter(|value| usable_socket(value))
        {
            return Some(OsStr::from_bytes(value).into());
        }
        let status = std::fs::read_to_string(format!("/proc/{process}/status")).ok()?;
        let parent = status.lines().find_map(|line| line.strip_prefix("PPid:"))?;
        process = parent.trim().parse().ok()?;
    }
    None
}

/// The `hook` command: passes what gemini-cli says on to the session and prints
/// its answer. It never fails, which gemini-cli would show the user.
pub fn hook() {
    let input: Value = serde_json::from_reader(io::stdin().lock()).unwrap_or(Value::Null);
    let ask = || -> Option<Value> {
        let mut stream = UnixStream::connect(session_socket()?).ok()?;
        let message = json!({"jsonrpc": "2.0", "id": 1, "method": "grs/hook", "params": input});
        writeln!(stream, "{message}").ok()?;
        let mut line = String::new();
        BufReader::new(stream).read_line(&mut line).ok()?;
        serde_json::from_str::<Value>(&line)
            .ok()?
            .get_mut("result")
            .map(Value::take)
    };
    let answer = || {
        ask().unwrap_or_else(|| {
            // A gemini started by hand lists our commands too, and its model
            // should not be asked what they mean.
            match input["prompt"].as_str().and_then(turns::command) {
                Some(verb) => json!({"decision": "deny",
                    "reason": format!("/{verb} works in gemini-rs only")}),
                None => json!({}),
            }
        })
    };
    println!("{}", answer());
}

/// File and command tools of gemini-cli that ours replace. Its screen keeps
/// what only it can do, such as asking the user a question.
const REPLACED: &str = r#"[[rule]]
toolName = ["read_file", "read_many_files", "list_directory", "glob", "grep_search",
  "replace", "write_file", "run_shell_command", "list_background_processes",
  "read_background_output", "invoke_agent", "enter_plan_mode", "exit_plan_mode"]
decision = "deny"
priority = 999
"#;

/// What of ours runs unasked. Everything else gemini-cli asks the user about,
/// as its approval mode says.
fn allowed() -> String {
    format!(
        r#"
[[rule]]
mcpName = "{SERVER}"
toolName = ["read", "list", "search", "find_files", "process_output",
  "stop_process", "check", "delegate", "review"]
decision = "allow"
priority = 100

# Full name and no mcpName: gemini-cli takes a bare "plan" for a typo of
# "glob" and warns at every start.
[[rule]]
toolName = "mcp_{SERVER}_plan"
decision = "allow"
priority = 100

[[rule]]
mcpName = "{SERVER}"
toolName = ["edit", "write"]
decision = "allow"
priority = 100
modes = ["autoEdit"]
"#
    )
}

/// There is no conversation to drive: gemini-cli is on the screen.
struct NoAgent;

impl Transport for NoAgent {
    fn send(&mut self, _: &Value) -> io::Result<()> {
        Err(io::ErrorKind::Unsupported.into())
    }
    fn recv(&mut self, _: Option<Duration>) -> io::Result<Value> {
        Err(io::ErrorKind::Unsupported.into())
    }
}

/// gemini-cli owns the terminal and asks the user before a call reaches us. It
/// does not ask before plain reads, so those must stay inside the workspace,
/// unless the user started in yolo mode.
#[derive(Default)]
pub struct Screen {
    yolo: bool,
}

impl Ui for Screen {
    fn agent_text(&mut self, _: &str) {}
    fn notice(&mut self, _: &str) {}
    fn approve(&mut self, request: &ToolRequest) -> bool {
        self.yolo || request.kind != "read"
    }
}

/// The tools of one run, as the caller may set them up further.
pub struct Host(Client<NoAgent, Screen>);

impl Host {
    pub fn set_check(&mut self, command: Option<String>) {
        self.0.check = command;
    }
    pub fn set_on_edit(&mut self, command: Option<String>) {
        self.0.on_edit = command;
    }
    /// Lets the plain reading tool go anywhere, as the user asked nothing to be
    /// asked. gemini-cli does not tell us when the mode is changed later.
    pub fn set_yolo(&mut self, yolo: bool) {
        self.0.ui.yolo = yolo;
        self.0.yolo = yolo;
    }
    /// Has a turn that changed files pass `command`, asking for up to `retries`
    /// fixes.
    pub fn set_verify(&mut self, command: Option<String>, retries: u32) {
        self.0.turn.verify = command.map(|command| (command, retries));
    }
    pub fn set_permissions(&mut self, permissions: crate::permissions::Permissions) {
        self.0.permissions = permissions;
    }
    pub fn set_stall_timeout(&mut self, timeout: Option<Duration>) {
        self.0.stall_timeout = timeout;
    }
    pub fn set_stall_retries(&mut self, retries: u32) {
        self.0.stall_retries = retries;
    }
}

fn data_home() -> PathBuf {
    std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| {
            let home = std::env::var_os("HOME").unwrap_or_default();
            PathBuf::from(home).join(".local/share")
        })
}

/// Where gemini-cli records what a linked extension is.
fn record(home: &Path) -> PathBuf {
    home.join(".gemini/extensions")
        .join(EXTENSION)
        .join(".gemini-extension-install.json")
}

fn gemini(
    agent: &str,
    args: &[&str],
    directory: &Path,
    force_file_storage: bool,
) -> io::Result<()> {
    let mut command = Command::new(agent);
    command
        .args(args)
        .current_dir(directory)
        .stdin(Stdio::null());
    if force_file_storage {
        command.env(process::FORCE_FILE_STORAGE, "true");
    }
    let out = command
        .output()
        .map_err(|e| io::Error::new(e.kind(), format!("{agent}: {e}")))?;
    if out.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
    let hint = if stderr.to_ascii_lowercase().contains("integrity") {
        " (extension integrity store mismatch, e.g. keyring vs GEMINI_FORCE_FILE_STORAGE; \
         unlock the keyring or remove ~/.gemini/extension-integrity.json and re-run)"
    } else {
        ""
    };
    Err(io::Error::other(format!(
        "{agent} {}: {stderr}{hint}",
        args.join(" ")
    )))
}

/// Whether `~/.gemini/extension-integrity.json` has a record for `gemini-rs`.
/// If the user deleted the integrity store to recover from a key mismatch,
/// `.gemini-extension-install.json` still exists and `gemini-rs` must re-link.
fn has_integrity_record(home: &Path) -> bool {
    let file = home.join(".gemini/extension-integrity.json");
    let Ok(text) = std::fs::read_to_string(file) else {
        return false;
    };
    let Ok(parsed) = serde_json::from_str::<Value>(&text) else {
        return false;
    };
    parsed["store"][EXTENSION].is_object()
}

/// Registers the extension with gemini-cli unless it already is.
fn ensure_extension(agent: &str, home: &Path, force_file_storage: bool) -> io::Result<()> {
    let directory = data_home().join("gemini-rs/extension");
    std::fs::create_dir_all(&directory)?;
    let manifest = json!({
        "name": EXTENSION,
        "version": env!("CARGO_PKG_VERSION"),
        "mcpServers": {SERVER: {
            "command": std::env::current_exe()?,
            "args": ["mcp-proxy"],
            "env": {SOCKET: format!("${SOCKET}")},
            // Longer than any call of ours: the check may take half an hour.
            "timeout": 35 * 60 * 1000,
        }},
    });
    std::fs::write(
        directory.join("gemini-extension.json"),
        manifest.to_string(),
    )?;
    // gemini-cli reads a linked extension where it is, so this takes effect even
    // when the extension is registered already.
    let program = std::env::current_exe()?.display().to_string();
    let program = format!("'{}' hook", program.replace('\'', r"'\''"));
    let hook = |timeout: u64| {
        json!([{"hooks": [{"name": "gemini-rs", "type": "command",
                           "command": program, "timeout": timeout}]}])
    };
    let hooks = json!({"hooks": {
        "BeforeAgent": hook(60_000),
        // The user's check runs inside this one.
        "AfterAgent": hook(3_600_000),
        "SessionEnd": hook(5_000),
    }});
    std::fs::create_dir_all(directory.join("hooks"))?;
    std::fs::write(directory.join("hooks/hooks.json"), hooks.to_string())?;
    std::fs::create_dir_all(directory.join("commands"))?;
    // The model's to answer, unlike the commands below.
    std::fs::write(
        directory.join("commands/review.toml"),
        format!(
            "description = {}\nprompt = {}\n",
            Value::from("gemini-rs: have a fresh session review the uncommitted changes"),
            Value::from(format!(
                "Call mcp_{SERVER}_review, check each finding against the code, and tell me \
                 which hold. Change nothing yet. {{{{args}}}}"
            ))
        ),
    )?;
    for (verb, description) in turns::COMMANDS {
        std::fs::write(
            directory.join(format!("commands/{verb}.toml")),
            format!(
                "description = {}\nprompt = {}\n",
                Value::from(description),
                Value::from(turns::prompt_of(verb))
            ),
        )?;
    }
    let installed = std::fs::read_to_string(record(home))
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok());
    if let Some(installed) = &installed {
        if installed["source"].as_str().map(Path::new) == Some(&directory)
            && has_integrity_record(home)
        {
            return Ok(());
        }
        gemini(
            agent,
            &["extensions", "uninstall", EXTENSION],
            &directory,
            force_file_storage,
        )?;
    }
    eprintln!(
        "gemini-rs: registering its tools as a gemini extension (once; undo with \
         gemini-rs --remove-extension)"
    );
    let path = directory.display().to_string();
    gemini(
        agent,
        &["extensions", "link", &path, "--consent"],
        &directory,
        force_file_storage,
    )
}

pub fn remove_extension(agent: &str) -> io::Result<()> {
    gemini(
        agent,
        &["extensions", "uninstall", EXTENSION],
        Path::new("."),
        process::needs_file_storage(),
    )
}

/// Checks whether `gemini-cli`'s own configuration will prevent the `grs` MCP
/// server from loading in `workspace`. Returns a human-readable reason if so.
pub fn own_tools_blocked(home: &Path, workspace: &Path) -> Option<String> {
    let user = settings::read(home).ok().flatten().unwrap_or_default();
    let project = settings::read(workspace).ok().flatten().unwrap_or_default();
    let matches_grs = |name: &str| {
        let lower = name.trim().to_ascii_lowercase();
        lower == SERVER || lower == format!("ext:{EXTENSION}:{SERVER}")
    };

    for cfg in [&user, &project] {
        if cfg
            .get("admin")
            .and_then(|a| a.get("extensions"))
            .and_then(|e| e.get("enabled"))
            == Some(&Value::Bool(false))
        {
            return Some("extensions are disabled by admin.extensions.enabled".into());
        }
        if cfg
            .get("admin")
            .and_then(|a| a.get("mcp"))
            .and_then(|m| m.get("enabled"))
            == Some(&Value::Bool(false))
        {
            return Some("MCP servers are disabled by admin.mcp.enabled".into());
        }
    }

    // Workspace settings override user settings when present.
    let mcp_list = |key: &str| {
        project
            .get("mcp")
            .and_then(|m| m.get(key))
            .or_else(|| user.get("mcp").and_then(|m| m.get(key)))
            .and_then(Value::as_array)
    };
    if let Some(allowed) = mcp_list("allowed")
        && !allowed.iter().filter_map(Value::as_str).any(matches_grs)
    {
        return Some(format!(
            "MCP server '{SERVER}' is not in mcp.allowed (add \"{SERVER}\" or \
             \"ext:{EXTENSION}:{SERVER}\" to settings.json)"
        ));
    }
    if let Some(excluded) = mcp_list("excluded")
        && excluded.iter().filter_map(Value::as_str).any(matches_grs)
    {
        return Some(format!(
            "MCP server '{SERVER}' is blocked by mcp.excluded in settings.json"
        ));
    }

    if !extension_enabled(home, workspace) {
        return Some(format!(
            "the {EXTENSION} extension is disabled for this workspace \
             (run `gemini extensions enable {EXTENSION}`)"
        ));
    }

    if !mcp_server_enabled(home) {
        return Some(format!(
            "MCP server '{SERVER}' is disabled in mcp-server-enablement.json \
             (run `gemini mcp enable {SERVER}`)"
        ));
    }

    let folder_trust_enabled = user
        .get("security")
        .and_then(|s| s.get("folderTrust"))
        .and_then(|f| f.get("enabled"))
        .and_then(Value::as_bool)
        .unwrap_or(true);
    if folder_trust_enabled && folder_explicitly_untrusted(home, workspace) {
        return Some(
            "this workspace is marked untrusted in trustedFolders.json \
             (trust the folder to use gemini-rs tools)"
                .into(),
        );
    }

    None
}

fn with_slashes(path: &str) -> String {
    let mut s = path.replace('\\', "/");
    if !s.starts_with('/') {
        s.insert(0, '/');
    }
    if !s.ends_with('/') {
        s.push('/');
    }
    s
}

/// Mirrors gemini-cli's `ExtensionEnablementManager.isEnabled`.
fn extension_enabled(home: &Path, workspace: &Path) -> bool {
    let file = home.join(".gemini/extensions/extension-enablement.json");
    let Ok(text) = std::fs::read_to_string(file) else {
        return true;
    };
    let Ok(config) = serde_json::from_str::<Value>(&text) else {
        return true;
    };
    let Some(overrides) = config[EXTENSION]["overrides"].as_array() else {
        return true;
    };
    let current = with_slashes(&workspace.to_string_lossy());
    let mut enabled = true;
    for rule in overrides.iter().filter_map(Value::as_str) {
        let is_disable = rule.starts_with('!');
        let rest = rule.strip_prefix('!').unwrap_or(rule);
        let include_subdirs = rest.ends_with('*');
        let base = rest.strip_suffix('*').unwrap_or(rest);
        let matched = if include_subdirs {
            current.starts_with(base)
        } else {
            current == with_slashes(base)
        };
        if matched {
            enabled = !is_disable;
        }
    }
    enabled
}

/// Mirrors gemini-cli's `McpServerEnablementManager.isFileEnabled`.
fn mcp_server_enabled(home: &Path) -> bool {
    let file = home.join(".gemini/mcp-server-enablement.json");
    let Ok(text) = std::fs::read_to_string(file) else {
        return true;
    };
    let Ok(Value::Object(map)) = serde_json::from_str::<Value>(&text) else {
        return true;
    };
    let full = format!("ext:{EXTENSION}:{SERVER}");
    for (key, value) in map {
        let lower = key.trim().to_ascii_lowercase();
        if (lower == SERVER || lower == full) && value["enabled"] == Value::Bool(false) {
            return false;
        }
    }
    true
}

/// True only when `trustedFolders.json` explicitly marks `workspace` (or its
/// longest matching ancestor) as `DO_NOT_TRUST`. Unknown folders return false
/// so interactive `gemini-cli` can still prompt the user to trust them.
fn folder_explicitly_untrusted(home: &Path, workspace: &Path) -> bool {
    let file = home.join(".gemini/trustedFolders.json");
    let Ok(text) = std::fs::read_to_string(file) else {
        return false;
    };
    let Ok(Value::Object(map)) = serde_json::from_str::<Value>(&text) else {
        return false;
    };
    let real_ws = workspace
        .canonicalize()
        .unwrap_or_else(|_| workspace.to_path_buf());
    let mut longest: Option<(usize, &str)> = None;
    for (rule_path, level) in &map {
        let Some(level) = level.as_str() else {
            continue;
        };
        let path = Path::new(rule_path);
        let effective = if level == "TRUST_PARENT" {
            path.parent().unwrap_or(path)
        } else {
            path
        };
        let real_effective = effective
            .canonicalize()
            .unwrap_or_else(|_| effective.to_path_buf());
        if real_ws.starts_with(&real_effective)
            && longest.is_none_or(|(len, _)| rule_path.len() > len)
        {
            longest = Some((rule_path.len(), level));
        }
    }
    matches!(longest, Some((_, "DO_NOT_TRUST")))
}

/// Runs gemini-cli on the terminal until the user leaves it. `args` are passed
/// on to it.
pub fn run(
    setup: &Setup,
    workspace: &Path,
    args: &[String],
    relay: bool,
    statusline: bool,
    configure: impl FnOnce(&mut Host),
) -> io::Result<bool> {
    let home = rules::home();
    let force_file_storage = process::needs_file_storage();
    if force_file_storage {
        eprintln!(
            "gemini-rs: headless or locked keyring; using {}=true",
            process::FORCE_FILE_STORAGE
        );
    }
    let mut own_tools = setup.own_tools;
    if own_tools && let Some(reason) = own_tools_blocked(&home, workspace) {
        if sandbox::enabled() {
            return Err(io::Error::other(format!(
                "gemini will not load gemini-rs's tools ({reason}), and its own are not sandboxed"
            )));
        }
        eprintln!("gemini-rs: {reason}\ngemini-rs: starting gemini with its own tools only");
        own_tools = false;
    }
    let endpoint = match ensure_extension(&setup.agent, &home, force_file_storage) {
        Ok(()) => Some(Endpoint::open()?),
        // Its own commands would run outside the sandbox.
        Err(error) if sandbox::enabled() => return Err(error),
        Err(error) => {
            eprintln!("gemini-rs: {error}\ngemini-rs: starting gemini with its own tools only");
            own_tools = false;
            None
        }
    };
    let mut host = Host(Client::new(
        NoAgent,
        Screen::default(),
        workspace.to_path_buf(),
    ));
    host.0.interrupts = &INTERRUPTS;
    host.0.files = own_tools;
    host.0.instructions = setup.rules;
    host.0.hosted = true;
    host.0.turn.journal = Some(state::dir());
    host.0.stall_log = Some(state::dir().join("stalls.log"));
    if setup.delegate {
        let helpers = Setup {
            delegate: false,
            ..setup.clone()
        };
        host.0.delegate = Some(session::delegate(
            helpers,
            workspace.to_path_buf(),
            &INTERRUPTS,
        ));
    }
    configure(&mut host);
    host.0.turn.any_change = !own_tools;

    let mut command = Command::new(&setup.agent);
    command.current_dir(workspace);
    if std::env::var_os(HEADERS_TIMEOUT_ENV).is_none() {
        command.env(HEADERS_TIMEOUT_ENV, DEFAULT_HEADERS_TIMEOUT_MS);
    }
    if force_file_storage {
        command.env(process::FORCE_FILE_STORAGE, "true");
    }
    if let Some(endpoint) = &endpoint {
        command.env(SOCKET, endpoint.socket());
        let mut policy = allowed() + &host.0.permissions.gemini_rules(SERVER);
        if own_tools {
            policy += REPLACED;
            let prompt = endpoint.directory().join("system.md");
            let system = rules::system_prompt(workspace, &home, SERVER, setup.rules)?;
            if let Some(warning) = system.warning {
                eprintln!("gemini-rs: {warning}");
            }
            std::fs::write(&prompt, system.text)?;
            command.env("GEMINI_SYSTEM_MD", prompt);
            let file = endpoint.directory().join("tools.toml");
            std::fs::write(&file, policy)?;
            command.arg("--policy").arg(file);
            // Naming any policy replaces the user's own folder, so name that too.
            let own = home.join(".gemini/policies");
            if own.is_dir() {
                command.arg("--policy").arg(own);
            }
        }
    }
    host.0.tools = endpoint;
    command.args(args);
    if let Some(model) = setup.model.as_ref().or(setup.default_model.as_ref()) {
        command.args(["--model", model]);
    }
    let parent = std::process::id();
    // SAFETY: between fork and exec only async signal safe calls are made.
    unsafe {
        command.pre_exec(move || {
            // gemini must not be left on the terminal if gemini-rs is killed.
            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
            if libc::getppid() as u32 != parent {
                return Err(io::ErrorKind::Other.into());
            }
            Ok(())
        });
    }
    let mut typing = None;
    if relay && io::stdin().is_terminal() && io::stdout().is_terminal() {
        let watch = Arc::new(Watch::default());
        let look = statusline.then(|| Look {
            colour: std::env::var_os("NO_COLOR").is_none_or(|value| value.is_empty()),
            effort: Some((
                thinking::MODEL.to_string(),
                thinking::level(&home, workspace),
            )),
            resets: Some(state::dir().join("resets.json")),
            stall: Some(Arc::clone(&watch.stalled)),
            watch: Some(Arc::clone(&watch)),
        });
        match Relay::start(look, Some(Arc::clone(&watch))) {
            Ok((ends, relay)) => {
                command.stdin(ends.input);
                if let Some((output, errors)) = ends.output {
                    command.stdout(output).stderr(errors);
                }
                host.0.watch = Some(watch);
                typing = Some(relay);
            }
            Err(error) => eprintln!("gemini-rs: typing goes to gemini as it is: {error}"),
        }
    }
    let mut child = command
        .spawn()
        .map_err(|e| io::Error::new(e.kind(), format!("{}: {e}", setup.agent)))?;
    let status = host.0.host(&mut child);
    // The terminal is the user's again before anything more is said.
    drop(typing);
    let status = status?;
    if host.0.forced_exit() {
        eprintln!("gemini-rs: gemini hung during exit cleanup and was stopped");
    }
    let listed = host.0.tools.as_ref().is_some_and(|t| t.listed);
    if own_tools && !listed {
        let file_storage = force_file_storage
            || std::env::var(process::FORCE_FILE_STORAGE).is_ok_and(|v| v == "true");
        if file_storage && home.join(".gemini/extension-integrity.json").exists() {
            eprintln!(
                "gemini-rs: gemini never loaded its tools (if extension integrity verification \
                 failed due to keyring vs file storage, unlock the keyring or remove \
                 ~/.gemini/extension-integrity.json and re-run gemini-rs)"
            );
        } else {
            eprintln!(
                "gemini-rs: gemini never loaded its tools (extensions or MCP turned off?); \
                 use gemini-rs --gemini-tools"
            );
        }
    }
    if host.0.turn.called && host.0.turn.id == 0 {
        eprintln!("{NO_HOOKS}");
    }
    Ok(status.success() || host.0.forced_exit())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `ALL_BUILTIN_TOOL_NAMES` of gemini-cli 0.74.1.
    const BUILTIN: [&str; 27] = [
        "glob",
        "write_todos",
        "write_file",
        "google_web_search",
        "web_fetch",
        "replace",
        "run_shell_command",
        "grep_search",
        "read_many_files",
        "read_file",
        "list_directory",
        "activate_skill",
        "ask_user",
        "tracker_create_task",
        "tracker_update_task",
        "tracker_get_task",
        "tracker_list_tasks",
        "tracker_add_dependency",
        "tracker_visualize",
        "get_internal_docs",
        "enter_plan_mode",
        "exit_plan_mode",
        "update_topic",
        "complete_task",
        "invoke_agent",
        "read_mcp_resource",
        "list_mcp_resources",
    ];

    fn distance(a: &str, b: &str) -> usize {
        let mut row: Vec<usize> = (0..=b.len()).collect();
        for (i, x) in a.bytes().enumerate() {
            let mut before = std::mem::replace(&mut row[0], i + 1);
            for (j, y) in b.bytes().enumerate() {
                let cost = before + usize::from(x != y);
                before = row[j + 1];
                row[j + 1] = cost.min(row[j] + 1).min(before + 1);
            }
        }
        row[b.len()]
    }

    /// The quoted names on the `toolName` lines of a policy.
    fn tool_names(policy: &str) -> Vec<&str> {
        policy
            .split("toolName = ")
            .skip(1)
            .flat_map(|rest| {
                let end = if rest.starts_with('[') { ']' } else { '\n' };
                let value = rest.split(end).next().unwrap_or_default();
                value.split('"').skip(1).step_by(2)
            })
            .collect()
    }

    /// gemini-cli warns at startup about a name, `mcpName` or not, that is
    /// within three letters of one of its own.
    #[test]
    fn no_allowed_name_reads_to_gemini_as_a_typo() {
        let policy = allowed();
        let names = tool_names(&policy);
        assert!(names.contains(&"read"), "{names:?}");
        for name in names {
            let near = BUILTIN.iter().find(|own| distance(name, own) <= 3);
            assert!(
                BUILTIN.contains(&name) || near.is_none(),
                "{name} is taken for {near:?}"
            );
        }
        // `mcpName` would put the server's prefix on the full name again.
        let rule = policy
            .split("[[rule]]")
            .find(|rule| rule.contains(&format!("\"mcp_{SERVER}_plan\"")))
            .expect("plan stays allowed");
        assert!(rule.contains("decision = \"allow\""), "{rule}");
        assert!(!rule.contains("mcpName ="), "{rule}");
    }

    #[test]
    fn own_tools_blocked_checks_allowlist_excludelist_admin_and_trust() {
        let root = std::env::temp_dir().join(format!("gemini-rs-preflight-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let home = root.join("home");
        let ws = root.join("ws");
        std::fs::create_dir_all(home.join(".gemini")).unwrap();
        std::fs::create_dir_all(&ws).unwrap();

        // Clean home/workspace: allowed.
        assert_eq!(own_tools_blocked(&home, &ws), None);

        // mcp.allowed with full extension server id allows grs.
        std::fs::write(
            home.join(".gemini/settings.json"),
            r#"{"mcp": {"allowed": ["ext:gemini-rs:grs"]}}"#,
        )
        .unwrap();
        assert_eq!(own_tools_blocked(&home, &ws), None);

        // mcp.excluded blocks grs.
        std::fs::write(
            home.join(".gemini/settings.json"),
            r#"{"mcp": {"excluded": ["grs"]}}"#,
        )
        .unwrap();
        assert!(own_tools_blocked(&home, &ws).is_some_and(|r| r.contains("mcp.excluded")));

        // admin.mcp.enabled = false blocks grs.
        std::fs::write(
            home.join(".gemini/settings.json"),
            r#"{"admin": {"mcp": {"enabled": false}}}"#,
        )
        .unwrap();
        assert!(own_tools_blocked(&home, &ws).is_some_and(|r| r.contains("admin.mcp.enabled")));

        // folderTrust disabled ignores DO_NOT_TRUST.
        std::fs::write(
            home.join(".gemini/settings.json"),
            r#"{"security": {"folderTrust": {"enabled": false}}}"#,
        )
        .unwrap();
        std::fs::write(
            home.join(".gemini/trustedFolders.json"),
            json!({ ws.display().to_string(): "DO_NOT_TRUST" }).to_string(),
        )
        .unwrap();
        assert_eq!(own_tools_blocked(&home, &ws), None);

        let _ = std::fs::remove_dir_all(&root);
    }
}
