//! `gemini-rs doctor`: runs the installed gemini-cli against a fake model and
//! looks at what the model would be given. gemini-rs relies on how gemini-cli
//! names its tools, reads its policy and prompt files and loads extensions, so
//! an update can change any of that without a word.
use crate::process::Tracked;
use serde_json::{Value, json};
use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::DirBuilderExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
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
const OURS: [&str; 10] = [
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
    findings.push(finding(
        prompt.contains(SKILL_MARK) && !prompt.contains("${AgentSkills}"),
        "skills are listed",
        "the model is not told about the user's skills".into(),
    ));
    findings
}

/// Stands in for the model: asks for one file to be read, then stops.
pub struct FakeApi {
    url: String,
    requests: Arc<Mutex<Vec<Value>>>,
}

impl FakeApi {
    pub fn start(file: &str) -> io::Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let url = format!("http://{}", listener.local_addr()?);
        let requests = Arc::new(Mutex::new(Vec::new()));
        let (seen, file) = (Arc::clone(&requests), file.to_string());
        thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { break };
                let (seen, file) = (Arc::clone(&seen), file.clone());
                // A request that cannot be read shows up as one that never came.
                thread::spawn(move || answer(stream, &seen, &file));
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

fn answer(mut stream: TcpStream, seen: &Mutex<Vec<Value>>, file: &str) -> io::Result<()> {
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
        let answered = body["contents"].to_string().contains("functionResponse");
        let read = declared(&body)
            .into_iter()
            .find(|name| name.starts_with("mcp_") && name.ends_with("_read"));
        match read {
            Some(name) if !answered => {
                json!({"functionCall": {"name": name, "args": {"path": file}}})
            }
            _ => json!({"text": "done"}),
        }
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
    let mut command = sandbox.command(std::env::current_exe()?, api.url());
    command
        .arg("--agent-path")
        .arg(agent)
        .arg("--cwd")
        .arg(sandbox.0.join("ws"))
        .args(how);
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
        for finding in check(&agent, name, server, &how)? {
            fine &= finding.ok;
            let mark = if finding.ok { "ok  " } else { "FAIL" };
            println!("  {mark} {}", crate::ui::sanitize(&finding.what));
        }
    }
    if !fine {
        println!(
            "\ngemini-rs and this gemini-cli do not fit. Until gemini-rs is updated, \
             use gemini-rs --gemini-tools."
        );
    }
    Ok(fine)
}
