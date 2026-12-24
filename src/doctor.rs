//! `gemini-rs doctor`: runs the installed gemini-cli against a fake model and
//! looks at what the model would be given. gemini-rs relies on how gemini-cli
//! names its tools, reads its policy and prompt files and loads extensions, so
//! an update can change any of that without a word.
use crate::process::Tracked;
use serde_json::{Value, json};
use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::fs::DirBuilderExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

/// Text only gemini-rs's system prompt has.
pub const PROMPT_MARK: &str = "through gemini-rs";
/// The description of a skill made up for the check.
pub const SKILL_MARK: &str = "gemini-rs-doctor-skill";
/// What is in the file the model is made to read.
const FILE_MARK: &str = "gemini-rs-doctor-file";
const PROBE: &str = "probe.txt";
const LIMIT: Duration = Duration::from_secs(90);

/// Tools every session of ours must offer.
const OURS: [&str; 11] = [
    "read",
    "list",
    "search",
    "find_files",
    "edit",
    "write",
    "run_command",
    "process_output",
    "stop_process",
    "check",
    "plan",
];

/// Tools of gemini-cli that gemini-rs knowingly leaves in place. Anything else
/// may be a new way to read, change or run things past gemini-rs.
const KEPT: [&str; 11] = [
    "web_fetch",
    "google_web_search",
    "write_todos",
    "activate_skill",
    "ask_user",
    "update_topic",
    "save_memory",
    "complete_task",
    "get_internal_docs",
    "list_mcp_resources",
    "read_mcp_resource",
];

#[derive(Debug, Clone)]
pub struct Finding {
    pub ok: bool,
    pub what: String,
}

fn finding(ok: bool, good: &str, bad: String) -> Finding {
    Finding {
        ok,
        what: if ok { good.into() } else { bad },
    }
}

fn declared(body: &Value) -> Vec<&str> {
    body["tools"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|tool| tool["functionDeclarations"].as_array())
        .flatten()
        .filter_map(|function| function["name"].as_str())
        .collect()
}

/// Judges the first request of a session, whose tools are served by the MCP
/// server `server`.
pub fn judge(body: &Value, server: &str) -> Vec<Finding> {
    let tools = declared(body);
    let missing: Vec<&str> = OURS
        .into_iter()
        .filter(|name| !tools.contains(&format!("mcp_{server}_{name}").as_str()))
        .collect();
    let mut findings = vec![finding(
        missing.is_empty(),
        "gemini-rs's tools are offered",
        format!("gemini-rs's tools are missing: {}", missing.join(", ")),
    )];
    let others: Vec<&&str> = tools
        .iter()
        .filter(|name| !name.starts_with("mcp_") && !KEPT.contains(name))
        .collect();
    if others.is_empty() {
        findings.push(finding(
            true,
            "no other file or command tool",
            String::new(),
        ));
    }
    findings.extend(others.into_iter().map(|name| Finding {
        ok: false,
        what: format!("gemini-cli offers a tool gemini-rs does not expect: {name}"),
    }));
    let prompt = body["systemInstruction"].to_string();
    findings.push(finding(
        prompt.contains(PROMPT_MARK),
        "the system prompt is gemini-rs's",
        "gemini-rs's system prompt was not used".into(),
    ));
    // A name the model is told of but cannot call invites made-up calls.
    let prefix = format!("mcp_{server}_");
    let mut unknown: Vec<String> = prompt
        .match_indices(&prefix)
        .map(|(at, _)| {
            prompt[at..]
                .chars()
                .take_while(|c| c.is_ascii_lowercase() || *c == '_')
                .collect::<String>()
        })
        .filter(|name| !tools.contains(&name.as_str()))
        .collect();
    unknown.sort();
    unknown.dedup();
    findings.push(finding(
        unknown.is_empty(),
        "the prompt names only tools that are offered",
        format!(
            "the prompt names tools that are not offered: {}",
            unknown.join(", ")
        ),
    ));
    findings.push(finding(
        prompt.contains(SKILL_MARK) && !prompt.contains("${AgentSkills}"),
        "skills are listed",
        "the model is not told about the user's skills".into(),
    ));
    findings
}

/// Stands in for the model: asks for one call after another, then stops.
pub struct FakeApi {
    url: String,
    requests: Arc<Mutex<Vec<Value>>>,
}

impl FakeApi {
    /// Asks for one file to be read.
    pub fn start(file: &str) -> io::Result<Self> {
        Self::scripted(vec![("read", json!({"path": file}))])
    }

    /// Asks for these calls of our tools, each after the one before is answered.
    pub fn scripted(calls: Vec<(&'static str, Value)>) -> io::Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let url = format!("http://{}", listener.local_addr()?);
        let requests = Arc::new(Mutex::new(Vec::new()));
        let (seen, calls) = (Arc::clone(&requests), Arc::new(calls));
        thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { break };
                let (seen, calls) = (Arc::clone(&seen), Arc::clone(&calls));
                // A request that cannot be read shows up as one that never came.
                thread::spawn(move || answer(stream, &seen, &calls));
            }
        });
        Ok(Self { url, requests })
    }

    pub fn url(&self) -> &str {
        &self.url
    }

    /// The bodies of the conversation turns asked for so far.
    pub fn requests(&self) -> Vec<Value> {
        self.requests
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

fn answer(
    mut stream: TcpStream,
    seen: &Mutex<Vec<Value>>,
    calls: &[(&str, Value)],
) -> io::Result<()> {
    stream.set_read_timeout(Some(LIMIT))?;
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut first = String::new();
    reader.read_line(&mut first)?;
    let mut length = 0;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line)? == 0 || line.trim().is_empty() {
            break;
        }
        if let Some((name, value)) = line.split_once(':')
            && name.eq_ignore_ascii_case("content-length")
        {
            length = value.trim().parse().unwrap_or(0);
        }
    }
    let mut body = Vec::new();
    reader.take(length).read_to_end(&mut body)?;
    let body: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);

    let turn = first.contains("streamGenerateContent");
    let part = if turn {
        seen.lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(body.clone());
        let answered = body["contents"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|content| content["parts"].as_array())
            .flatten()
            .filter(|part| !part["functionResponse"].is_null())
            .count();
        let call = calls.get(answered).and_then(|(tool, args)| {
            let name = declared(&body)
                .into_iter()
                .find(|n| n.starts_with("mcp_") && n.ends_with(&format!("_{tool}")))?;
            Some(json!({"functionCall": {"name": name, "args": args}}))
        });
        call.unwrap_or_else(|| json!({"text": "done"}))
    } else {
        json!({"text": r#"{"reasoning":"done","next_speaker":"user"}"#})
    };
    let reply = if first.contains("countTokens") {
        json!({"totalTokens": 1})
    } else {
        json!({
            "candidates": [{"content": {"role": "model", "parts": [part]},
                            "finishReason": "STOP", "index": 0}],
            "usageMetadata": {"promptTokenCount": 1, "candidatesTokenCount": 1,
                              "totalTokenCount": 2},
        })
    };
    let (kind, text) = if turn {
        ("text/event-stream", format!("data: {reply}\n\n"))
    } else {
        ("application/json", reply.to_string())
    };
    write!(
        stream,
        "HTTP/1.1 200 OK\r\nContent-Type: {kind}\r\nContent-Length: {}\r\n\
         Connection: close\r\n\r\n{text}",
        text.len()
    )
}

/// A home of its own, so that nothing of the user's is touched and no sign-in
/// is used.
struct Sandbox(PathBuf);

impl Sandbox {
    fn new(name: &str) -> io::Result<Self> {
        let root =
            std::env::temp_dir().join(format!("gemini-rs-doctor-{}-{name}", std::process::id()));
        fs::DirBuilder::new().mode(0o700).create(&root)?;
        let sandbox = Self(root);
        let skill = sandbox.0.join("home/.gemini/skills/doctor");
        fs::create_dir_all(&skill)?;
        fs::create_dir_all(sandbox.0.join("ws"))?;
        fs::write(
            skill.join("SKILL.md"),
            format!("---\nname: doctor\ndescription: {SKILL_MARK}\n---\nnothing\n"),
        )?;
        let settings = json!({
            "security": {"auth": {"selectedType": "gemini-api-key"},
                         "folderTrust": {"enabled": false}},
            "general": {"enableAutoUpdate": false,
                        "enableAutoUpdateNotification": false},
            "privacy": {"usageStatisticsEnabled": false},
            "model": {"name": "gemini-2.5-pro"},
        });
        fs::write(
            sandbox.0.join("home/.gemini/settings.json"),
            settings.to_string(),
        )?;
        fs::write(sandbox.0.join("ws").join(PROBE), FILE_MARK)?;
        Ok(sandbox)
    }

    fn workspace(&self) -> PathBuf {
        self.0.join("ws")
    }

    /// gemini-rs as the user would start it here.
    fn gemini_rs(&self, agent: &Path, api: &str, how: &[&str]) -> io::Result<Command> {
        let mut command = self.command(std::env::current_exe()?, api);
        command
            .arg("--agent-path")
            .arg(agent)
            .arg("--cwd")
            .arg(self.workspace())
            .args(how);
        Ok(command)
    }

    /// The environment holds nothing of the user's but where programs are.
    fn command(&self, program: impl AsRef<std::ffi::OsStr>, api: &str) -> Command {
        let mut command = Command::new(program);
        let home = self.0.join("home");
        command
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("LANG", "C.UTF-8")
            .env("HOME", &home)
            .env("XDG_DATA_HOME", home.join(".local/share"))
            .env("XDG_STATE_HOME", home.join(".local/state"))
            .env("XDG_CONFIG_HOME", home.join(".config"))
            .env("GEMINI_API_KEY", "not-a-key")
            .env("GOOGLE_GEMINI_BASE_URL", api)
            .stdin(Stdio::null());
        command
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Runs to the end or the time limit; returns the end of what it wrote.
fn finish(mut command: Command, log: &Path) -> io::Result<String> {
    let file = fs::File::create(log)?;
    let mut child = command
        .stdout(file.try_clone()?)
        .stderr(file)
        .process_group(0)
        .spawn()?;
    let _tracked = Tracked::new(child.id());
    let started = Instant::now();
    while child.try_wait()?.is_none() && started.elapsed() < LIMIT {
        thread::sleep(Duration::from_millis(50));
    }
    // SAFETY: kill only takes a process group id and a signal number.
    unsafe { libc::kill(-(child.id() as libc::pid_t), libc::SIGKILL) };
    child.wait()?;
    let text = String::from_utf8_lossy(&fs::read(log)?).into_owned();
    let skip = text.chars().count().saturating_sub(600);
    Ok(text.chars().skip(skip).collect())
}

/// One way gemini-rs starts a session.
fn check(agent: &Path, name: &str, server: &str, how: &[&str]) -> io::Result<Vec<Finding>> {
    let sandbox = Sandbox::new(server)?;
    let api = FakeApi::start(PROBE)?;
    let command = sandbox.gemini_rs(agent, api.url(), how)?;
    let output = finish(command, &sandbox.0.join("log"))?;
    let requests = api.requests();
    let Some(first) = requests.iter().find(|r| !declared(r).is_empty()) else {
        return Ok(vec![Finding {
            ok: false,
            what: format!("{name}: gemini never asked the model anything\n{output}"),
        }]);
    };
    let mut findings = judge(first, server);
    // Only the screen has turns to keep.
    if server == "grs" {
        findings.push(finding(
            !output.contains(crate::native::NO_HOOKS),
            "gemini-cli tells of its turns",
            "gemini-cli ran no hooks: undo, verification and Esc will not work".into(),
        ));
    }
    findings.push(finding(
        requests
            .iter()
            .any(|r| r["contents"].to_string().contains(FILE_MARK)),
        "a tool call runs and its result comes back",
        "a call to gemini-rs's read tool brought nothing back".into(),
    ));
    Ok(findings)
}

/// Whether the level gemini-rs writes to the settings reaches the model.
fn check_thinking(agent: &Path) -> io::Result<Vec<Finding>> {
    let sandbox = Sandbox::new("thinking")?;
    let api = FakeApi::start(PROBE)?;
    let how = ["--headless-screen", "go", "--model", crate::thinking::MODEL];
    finish(
        sandbox.gemini_rs(agent, api.url(), &how)?,
        &sandbox.0.join("log"),
    )?;
    let level = api
        .requests()
        .iter()
        .find(|r| !declared(r).is_empty())
        .map(|r| r["generationConfig"]["thinkingConfig"]["thinkingLevel"].clone())
        .unwrap_or_default();
    Ok(vec![finding(
        level == "MEDIUM",
        "the model is asked to think at MEDIUM",
        format!("the model was not asked to think at MEDIUM but at {level}"),
    )])
}

/// Whether what an allow rule covers runs unasked, and only that. Without a
/// terminal nobody can be asked, so anything else is refused.
fn check_rules(agent: &Path) -> io::Result<Vec<Finding>> {
    let sandbox = Sandbox::new("rules")?;
    let rules = sandbox.0.join("home/.config/gemini-rs");
    fs::create_dir_all(&rules)?;
    fs::write(
        rules.join("permissions.json"),
        r#"{"allow": ["touch allowed*"]}"#,
    )?;
    let api = FakeApi::scripted(vec![
        ("run_command", json!({"command": "touch allowed-file"})),
        ("run_command", json!({"command": "touch other-file"})),
        // Reading here is allowed without a rule, reading elsewhere is not.
        ("run_command", json!({"command": "ls -a"})),
        ("run_command", json!({"command": "ls /"})),
    ])?;
    let command = sandbox.gemini_rs(agent, api.url(), &["--headless-ask", "go"])?;
    finish(command, &sandbox.0.join("log"))?;
    // What the commands printed, as the model was told it.
    let told = api
        .requests()
        .last()
        .map(|r| r["contents"].to_string())
        .unwrap_or_default();
    Ok(vec![
        finding(
            told.contains(PROBE),
            "reading the workspace runs unasked",
            "gemini-cli ignores the default allow rules".into(),
        ),
        finding(
            !told.contains("\\nusr\\n"),
            "reading outside it still needs you",
            "`ls /` ran unasked: gemini-cli dropped a rule that keeps it in the workspace".into(),
        ),
        finding(
            sandbox.workspace().join("allowed-file").exists(),
            "a command an allow rule covers runs unasked",
            "gemini-cli ignores the allow rules of permissions.json".into(),
        ),
        finding(
            !sandbox.workspace().join("other-file").exists(),
            "a command no rule covers still needs you",
            "a command that no allow rule covers ran unasked".into(),
        ),
    ])
}

/// Whether a command of the model's is held in the workspace under --sandbox.
fn check_sandbox(agent: &Path) -> io::Result<Vec<Finding>> {
    let sandbox = Sandbox::new("sandbox")?;
    let rules = sandbox.0.join("home/.config/gemini-rs");
    fs::create_dir_all(&rules)?;
    fs::write(rules.join("permissions.json"), r#"{"allow": ["touch *"]}"#)?;
    let outside = sandbox.0.join("escaped");
    let api = FakeApi::scripted(vec![
        ("run_command", json!({"command": "touch inside-file"})),
        (
            "run_command",
            json!({"command": format!("touch {}", outside.display())}),
        ),
    ])?;
    let how = ["--sandbox", "--headless-ask", "go"];
    let output = finish(
        sandbox.gemini_rs(agent, api.url(), &how)?,
        &sandbox.0.join("log"),
    )?;
    Ok(vec![
        finding(
            sandbox.workspace().join("inside-file").exists(),
            "a sandboxed command writes in the workspace",
            format!("nothing was written under the sandbox\n{output}"),
        ),
        finding(
            !outside.exists(),
            "and nowhere else",
            "a sandboxed command wrote outside the workspace".into(),
        ),
    ])
}

/// What gemini-cli shows on the terminal it was given.
type Shown = Arc<Mutex<Vec<u8>>>;

/// Starts `command` on a terminal of its own. Returns what types into it.
fn on_terminal(command: &mut Command) -> io::Result<(Child, fs::File, Shown)> {
    let (mut master, mut slave) = (-1, -1);
    let size = libc::winsize {
        ws_row: 50,
        ws_col: 160,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    // SAFETY: openpty fills in the two descriptors; the name and the settings
    // are not asked for.
    let opened = unsafe {
        libc::openpty(
            &mut master,
            &mut slave,
            std::ptr::null_mut(),
            std::ptr::null(),
            &size,
        )
    };
    if opened != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: both were just opened and belong to nothing else.
    let (master, slave) = unsafe { (fs::File::from_raw_fd(master), fs::File::from_raw_fd(slave)) };
    // SAFETY: only sets a flag on a descriptor we own.
    if unsafe { libc::fcntl(master.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) } != 0 {
        return Err(io::Error::last_os_error());
    }
    command
        .env("TERM", "xterm-256color")
        .stdin(slave.try_clone()?)
        .stdout(slave.try_clone()?)
        .stderr(slave);
    // SAFETY: between fork and exec only async signal safe calls are made.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() < 0 || libc::ioctl(0, libc::TIOCSCTTY, 0) < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let child = command.spawn()?;
    let shown = Shown::default();
    let (mut reader, seen) = (master.try_clone()?, Arc::clone(&shown));
    // Ends when the last process on the terminal has gone.
    thread::spawn(move || {
        let mut buffer = [0; 4096];
        while let Ok(n @ 1..) = reader.read(&mut buffer) {
            let mut seen = seen.lock().unwrap_or_else(PoisonError::into_inner);
            seen.extend_from_slice(&buffer[..n]);
        }
    });
    Ok((child, master, shown))
}

fn within(limit: Duration, mut done: impl FnMut() -> bool) -> bool {
    let started = Instant::now();
    while !done() && started.elapsed() < limit {
        thread::sleep(Duration::from_millis(100));
    }
    done()
}

/// On gemini-cli's screen itself: whether the output of a running command is
/// shown, and whether Esc stops it.
fn check_terminal(agent: &Path) -> io::Result<Vec<Finding>> {
    let sandbox = Sandbox::new("terminal")?;
    // The command line itself does not hold what the command prints.
    let script = "printf 'gemini-rs-%s\\n' shown; echo $$ >pid; exec sleep 60";
    let api = FakeApi::scripted(vec![("run_command", json!({"command": script}))])?;
    let mut command = sandbox.gemini_rs(agent, api.url(), &["-y", "--screen-prompt", "go"])?;
    let (mut child, mut keys, shown) = on_terminal(&mut command)?;
    let _tracked = Tracked::new(child.id());
    let pid = sandbox.workspace().join("pid");
    let number = || {
        let text = fs::read_to_string(&pid).ok()?;
        text.trim().parse::<libc::pid_t>().ok()
    };
    let started = within(LIMIT, || number().is_some());
    let text = || {
        let shown = shown.lock().unwrap_or_else(PoisonError::into_inner);
        String::from_utf8_lossy(&shown).into_owned()
    };
    let displayed = started
        && within(Duration::from_secs(10), || {
            text().contains("gemini-rs-shown")
        });
    // The footer painted over: without quota here, its bar is empty or low.
    let painted = started
        && within(Duration::from_secs(10), || {
            let text = text();
            text.contains("ctx ") && text.contains('░')
        });
    let running = number().map(|pid| PathBuf::from(format!("/proc/{pid}")));
    let stopped = match &running {
        Some(process) => {
            keys.write_all(b"\x1b")?;
            within(Duration::from_secs(10), || !process.exists())
        }
        None => false,
    };
    // A command that Esc did not stop has a process group of its own.
    if let (false, Some(pid)) = (stopped, number()) {
        // SAFETY: kill only takes a process group id and a signal number.
        unsafe { libc::kill(-pid, libc::SIGKILL) };
    }
    for signal in [libc::SIGTERM, libc::SIGKILL] {
        // SAFETY: as above; the child leads the session it was started in.
        unsafe { libc::kill(-(child.id() as libc::pid_t), signal) };
        within(Duration::from_secs(2), || {
            matches!(child.try_wait(), Ok(Some(_)))
        });
    }
    child.wait()?;
    if !started {
        return Ok(vec![Finding {
            ok: false,
            what: "gemini-cli's screen never ran the command it was given".into(),
        }]);
    }
    Ok(vec![
        finding(
            painted,
            "the status line shows a bar for the context",
            "gemini-cli's footer was not recognised, so no bars are drawn".into(),
        ),
        finding(
            displayed,
            "the output of a running command is shown",
            "gemini-cli does not show the output of a running command".into(),
        ),
        finding(
            stopped,
            "Esc stops a running command",
            "Esc does not stop a running command".into(),
        ),
    ])
}

fn report(findings: Vec<Finding>) -> bool {
    let mut fine = true;
    for finding in findings {
        fine &= finding.ok;
        let mark = if finding.ok { "ok  " } else { "FAIL" };
        println!("  {mark} {}", crate::ui::sanitize(&finding.what));
    }
    fine
}

/// Checks both ways of running and prints what it found. False if anything is
/// wrong.
pub fn run(agent: &str) -> io::Result<bool> {
    // The sessions run elsewhere, so a relative path would point nowhere.
    let agent = if agent.contains('/') {
        fs::canonicalize(agent)?
    } else {
        PathBuf::from(agent)
    };
    let version = Sandbox::new("version").and_then(|sandbox| {
        let mut command = sandbox.command(&agent, "http://127.0.0.1:9");
        command.arg("--version");
        finish(command, &sandbox.0.join("log"))
    })?;
    println!(
        "gemini-cli {}",
        version.trim().lines().last().unwrap_or("?")
    );
    let mut fine = true;
    for (name, server, how) in [
        ("gemini's screen", "grs", ["--headless-screen", "go"]),
        ("-p and --classic", "rs", ["-p", "go"]),
    ] {
        println!("{name}:");
        fine &= report(check(&agent, name, server, &how)?);
    }
    println!("thinking level:");
    fine &= report(check_thinking(&agent)?);
    println!("allow rules:");
    fine &= report(check_rules(&agent)?);
    println!("on a terminal:");
    fine &= report(check_terminal(&agent)?);
    println!("sandbox (only with --sandbox):");
    match crate::sandbox::usable(&std::env::temp_dir()) {
        Ok(()) => fine &= report(check_sandbox(&agent)?),
        Err(e) => println!("  --    {}", crate::ui::sanitize(&e.to_string())),
    }
    if !fine {
        println!(
            "\ngemini-rs and this gemini-cli do not fit. Until gemini-rs is updated, \
             use gemini-rs --gemini-tools."
        );
    }
    Ok(fine)
}
