#![cfg(target_os = "linux")]
//! What gemini-rs does around a turn on gemini-cli's screen: undo,
//! verification, allow rules and Esc.
use serde_json::{Value, json};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Instant;

const AGENT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/native-agent.sh");
const BIN: &str = env!("CARGO_BIN_EXE_gemini-rs");

fn workspace(name: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("turns-{name}"));
    let _ = fs::remove_dir_all(&dir);
    for sub in ["ws", "home", "run"] {
        fs::create_dir_all(dir.join(sub)).unwrap();
    }
    fs::write(dir.join("ws/a.txt"), "inside\n").unwrap();
    // The stand-in's own files are not the user's work.
    fs::write(
        dir.join("ws/.gitignore"),
        "args\nsystem.md\nsocket\npolicy.toml\ncalls.jsonl\nreplies.jsonl\nto\nfrom\nhook*\nt.jsonl\n",
    )
    .unwrap();
    let git = Command::new("git")
        .args(["init", "-q"])
        .current_dir(dir.join("ws"))
        .status()
        .unwrap();
    assert!(git.success());
    dir.canonicalize().unwrap()
}

fn command(dir: &Path, program: &str) -> Command {
    let mut command = Command::new(program);
    command
        .env("HOME", dir.join("home"))
        .env_remove("GEMINI_CLI_HOME")
        .env_remove("XDG_CONFIG_HOME")
        .env_remove("XDG_DATA_HOME")
        .env("XDG_STATE_HOME", dir.join("state"))
        .env("XDG_RUNTIME_DIR", dir.join("run"))
        .stdin(Stdio::null());
    command
}

/// Runs gemini-rs on a terminal, with these lines for the stand-in to follow.
fn start(dir: &Path, options: &str, lines: &[String]) -> String {
    let lines: String = lines.iter().map(|c| format!("{c}\n")).collect();
    fs::write(dir.join("ws/calls.jsonl"), lines).unwrap();
    let line = format!(
        "{BIN} --agent-path {AGENT} --cwd {} {options}",
        dir.join("ws").display()
    );
    let out = command(dir, "timeout")
        .args(["60", "script", "-qec", &line, "/dev/null"])
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// `gemini-rs <verb>` run by the user in the workspace.
fn ask(dir: &Path, verb: &str) -> (String, bool) {
    let out = command(dir, BIN)
        .args([verb, "--cwd"])
        .arg(dir.join("ws"))
        .output()
        .unwrap();
    let text = [out.stdout, out.stderr].concat();
    (
        String::from_utf8_lossy(&text).into_owned(),
        out.status.success(),
    )
}

fn call(id: u64, name: &str, arguments: Value) -> String {
    json!({"jsonrpc": "2.0", "id": id, "method": "tools/call",
           "params": {"name": name, "arguments": arguments}})
    .to_string()
}

/// What gemini-cli's hook sends at this point of a turn.
fn hook(id: u64, event: &str, mut input: Value) -> String {
    input["hook_event_name"] = event.into();
    json!({"jsonrpc": "2.0", "id": id, "method": "grs/hook", "params": input}).to_string()
}

fn before(id: u64, prompt: &str) -> String {
    hook(id, "BeforeAgent", json!({"prompt": prompt}))
}

fn after(id: u64) -> String {
    hook(id, "AfterAgent", json!({}))
}

fn write(id: u64, path: &str, content: &str) -> String {
    call(id, "write", json!({"path": path, "content": content}))
}

fn read(dir: &Path, file: &str) -> String {
    fs::read_to_string(dir.join("ws").join(file)).unwrap_or_default()
}

fn result(dir: &Path, id: u64) -> Value {
    let replies = read(dir, "replies.jsonl");
    replies
        .lines()
        .map(|l| serde_json::from_str::<Value>(l).unwrap())
        .find(|r| r["id"] == id)
        .unwrap_or_else(|| panic!("no reply {id}: {replies}"))["result"]
        .clone()
}

fn text(dir: &Path, id: u64) -> String {
    let result = result(dir, id);
    result["content"][0]["text"].as_str().unwrap().into()
}

#[test]
fn a_turn_can_be_looked_at_and_undone_afterwards() {
    let dir = workspace("undo");
    let edit = json!({"path": "a.txt", "old_string": "inside", "new_string": "first"});
    start(
        &dir,
        "",
        &[
            before(10, "one"),
            call(11, "edit", edit),
            after(12),
            before(20, "two"),
            write(21, "b.txt", "new\n"),
            call(900, "read", json!({"path": "a.txt"})),
            write(22, "a.txt", "second\n"),
            // No AfterAgent: the user pressed Esc.
        ],
    );
    let (diff, ok) = ask(&dir, "diff");
    assert!(
        ok && diff.contains("+second") && diff.contains("b.txt"),
        "{diff}"
    );
    assert!(!diff.contains("+first"), "{diff}");
    let (out, ok) = ask(&dir, "undo");
    assert!(
        ok && out.contains("a.txt") && out.contains("b.txt"),
        "{out}"
    );
    assert_eq!(read(&dir, "a.txt"), "first\n");
    assert!(!dir.join("ws/b.txt").exists());
    assert!(ask(&dir, "undo").1);
    assert_eq!(read(&dir, "a.txt"), "inside\n");
    let (out, ok) = ask(&dir, "undo");
    assert!(!ok && out.contains("nothing"), "{out}");
    // The model hears of it with the next prompt.
    start(&dir, "", &[before(30, "three"), before(31, "four")]);
    let context = result(&dir, 30)["hookSpecificOutput"]["additionalContext"].to_string();
    assert!(
        context.contains("reverted") && context.contains("a.txt"),
        "{context}"
    );
    let next = result(&dir, 31)["hookSpecificOutput"].to_string();
    assert!(!next.contains("reverted"), "{next}");
}

#[test]
fn undo_leaves_the_users_later_changes_alone() {
    let dir = workspace("kept");
    start(
        &dir,
        "",
        &[
            before(10, "one"),
            call(899, "read", json!({"path": "a.txt"})),
            write(11, "a.txt", "model\n"),
            after(12),
        ],
    );
    fs::write(dir.join("ws/a.txt"), "mine\n").unwrap();
    let (out, ok) = ask(&dir, "undo");
    assert!(!ok && out.contains("changed since"), "{out}");
    assert_eq!(read(&dir, "a.txt"), "mine\n");
}

#[test]
fn a_turn_that_changed_files_has_to_pass_the_check() {
    let dir = workspace("verify");
    start(
        &dir,
        "--verify 'echo broken-build; test -f ok' --retries 1",
        &[
            before(10, "nothing to do"),
            after(11),
            before(20, "work"),
            call(901, "read", json!({"path": "a.txt"})),
            write(21, "a.txt", "one\n"),
            after(22),
            // gemini-cli sends the reason back as the next prompt.
            before(23, "The check run after your changes failed. ..."),
            call(902, "read", json!({"path": "a.txt"})),
            write(24, "a.txt", "two\n"),
            after(25),
        ],
    );
    assert!(result(&dir, 11)["decision"].is_null());
    let failed = result(&dir, 22);
    assert_eq!(failed["decision"], "deny", "{failed}");
    assert!(
        failed["reason"].to_string().contains("broken-build"),
        "{failed}"
    );
    let last = result(&dir, 25);
    assert!(
        last["decision"].is_null(),
        "only one retry was allowed: {last}"
    );
    assert!(
        last["systemMessage"].to_string().contains("still fails"),
        "{last}"
    );
}

#[test]
fn a_hook_reaches_the_session_even_without_the_variable() {
    let dir = workspace("hook");
    let input = json!({"hook_event_name": "BeforeAgent", "prompt": "p"});
    fs::write(dir.join("ws/hook.json"), input.to_string()).unwrap();
    start(
        &dir,
        "",
        &[
            // gemini-cli strips variables from hooks in CI.
            "sh env -u GEMINI_RS_SOCKET \"$command\" hook <hook.json >hook.out".into(),
            call(903, "read", json!({"path": "a.txt"})),
            write(11, "a.txt", "changed\n"),
        ],
    );
    // Only the session answers with the reminder.
    let out = read(&dir, "hook.out");
    assert!(out.contains("[gemini-rs]"), "{out}");
    assert!(ask(&dir, "undo").1, "the turn was not recorded");
    // Without a session there is nothing to tell, and nothing to fail.
    let out = command(&dir, BIN)
        .arg("hook")
        .env_remove("GEMINI_RS_SOCKET")
        .output()
        .unwrap();
    assert!(out.status.success());
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "{}");
    let hooks =
        fs::read_to_string(dir.join("home/.local/share/gemini-rs/extension/hooks/hooks.json"))
            .unwrap();
    assert!(
        hooks.contains("BeforeAgent") && hooks.contains("AfterAgent"),
        "{hooks}"
    );
}

#[test]
fn esc_stops_the_command_that_is_running() {
    let dir = workspace("esc");
    let transcript = dir.join("ws/t.jsonl");
    // A cancel from before is not about this command.
    let cancel = r#"{"id":"x","type":"info","content":"Request cancelled."}"#;
    fs::write(&transcript, format!("{cancel}\n")).unwrap();
    let began = Instant::now();
    start(
        &dir,
        "",
        &[
            hook(
                10,
                "BeforeAgent",
                json!({"prompt": "p", "transcript_path": transcript}),
            ),
            call(
                11,
                "run_command",
                json!({"command": "sleep 1; echo survived"}),
            ),
            format!("sh (sleep 1; printf '%s\\n' '{cancel}' >>t.jsonl) &"),
            call(12, "run_command", json!({"command": "sleep 40"})),
            call(13, "run_command", json!({"command": "echo next"})),
        ],
    );
    assert!(began.elapsed().as_secs() < 20);
    assert!(text(&dir, 11).contains("survived"), "{}", text(&dir, 11));
    assert!(text(&dir, 12).contains("interrupted"), "{}", text(&dir, 12));
    assert!(
        text(&dir, 13).contains("exit status 0"),
        "{}",
        text(&dir, 13)
    );
}

#[test]
fn allow_rules_are_handed_to_gemini_so_that_it_does_not_ask() {
    let dir = workspace("allow");
    fs::create_dir_all(dir.join("home/.config/gemini-rs")).unwrap();
    fs::write(
        dir.join("home/.config/gemini-rs/permissions.json"),
        r#"{"allow": ["cargo test*", "a && b"]}"#,
    )
    .unwrap();
    start(&dir, "", &[]);
    let policy = read(&dir, "policy.toml");
    assert!(policy.contains("cargo test"), "{policy}");
    assert!(
        policy.contains(r#"modes = ["default", "autoEdit"]"#),
        "{policy}"
    );
    // gemini-cli drops a rule, and asks again, if a quantified group holds a
    // quantifier, which `(?:` already counts as.
    let pattern = policy
        .lines()
        .find_map(|line| line.strip_prefix("argsPattern = "))
        .unwrap();
    assert!(
        !pattern.contains("(?") && !pattern.contains(")?"),
        "{pattern}"
    );
    // Never more than one command, so this can match nothing.
    assert!(!policy.contains("a && b"), "{policy}");
}

fn denied(dir: &Path, id: u64) -> String {
    let result = result(dir, id);
    assert_eq!(result["decision"], "deny", "{result}");
    result["reason"].as_str().unwrap().into()
}

#[test]
fn slash_commands_show_and_undo_a_turn_without_asking_the_model() {
    let dir = workspace("slash");
    start(
        &dir,
        "",
        &[
            before(10, "one"),
            call(904, "read", json!({"path": "a.txt"})),
            write(11, "a.txt", "model\n"),
            after(12),
            before(13, "gemini-rs:diff"),
            before(14, "gemini-rs:undo"),
            before(15, "gemini-rs:undo"),
            before(16, "go on"),
        ],
    );
    assert!(denied(&dir, 13).contains("+model"));
    assert!(denied(&dir, 14).contains("a.txt"));
    assert_eq!(read(&dir, "a.txt"), "inside\n");
    assert!(denied(&dir, 15).contains("nothing"));
    let next = result(&dir, 16)["hookSpecificOutput"].to_string();
    assert!(next.contains("reverted"), "{next}");
    let commands = dir.join("home/.local/share/gemini-rs/extension/commands");
    for name in ["diff", "undo"] {
        let text = fs::read_to_string(commands.join(format!("{name}.toml"))).unwrap();
        assert!(text.contains(&format!("gemini-rs:{name}")), "{text}");
    }
    // A gemini started by hand has no turns to show, and no model to bother.
    let input = json!({"hook_event_name": "BeforeAgent", "prompt": "gemini-rs:undo"});
    fs::write(dir.join("hook.json"), input.to_string()).unwrap();
    let out = command(&dir, BIN)
        .arg("hook")
        .env_remove("GEMINI_RS_SOCKET")
        .stdin(fs::File::open(dir.join("hook.json")).unwrap())
        .output()
        .unwrap();
    let answer: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(answer["decision"], "deny", "{answer}");
}

#[test]
fn a_running_command_reports_what_it_prints() {
    let dir = workspace("progress");
    let script = "printf '\\033[31mp-%s\\033[0m\\n' one; sleep 2; echo over";
    let mut request: Value = serde_json::from_str(&call(11, "run_command", json!({}))).unwrap();
    request["params"]["arguments"]["command"] = script.into();
    request["params"]["_meta"] = json!({"progressToken": "tok"});
    let quiet = json!({"command": "sleep 2"});
    start(
        &dir,
        "",
        &[request.to_string(), call(12, "run_command", quiet)],
    );
    let replies = read(&dir, "replies.jsonl");
    let sent: Vec<Value> = replies
        .lines()
        .map(|l| serde_json::from_str::<Value>(l).unwrap())
        .filter(|m| m["method"] == "notifications/progress")
        .collect();
    assert!(!sent.is_empty(), "{replies}");
    for note in &sent {
        assert_eq!(note["params"]["progressToken"], "tok", "{note}");
    }
    let message = sent.last().unwrap()["params"]["message"].as_str().unwrap();
    assert!(message.contains("p-one"), "{message}");
    assert!(
        !message.contains('\u{1b}') && !message.contains("[31m"),
        "{message}"
    );
    assert!(text(&dir, 11).contains("over"));
    assert!(text(&dir, 12).contains("exit status 0"));
}

#[test]
fn yolo_reads_outside_the_workspace_without_a_second_call() {
    let dir = workspace("outside");
    fs::write(dir.join("far.txt"), "far away\n").unwrap();
    let far = dir.join("far.txt").display().to_string();
    let calls = [call(11, "read", json!({"path": far}))];
    start(&dir, "", &calls);
    assert_eq!(result(&dir, 11)["isError"], true);
    start(&dir, "-y", &calls);
    assert!(text(&dir, 11).contains("far away"), "{}", text(&dir, 11));
}

/// gemini-cli's AfterAgent, with what the model said last.
fn answered(id: u64, response: &str) -> String {
    let input = json!({"prompt_response": response, "stop_hook_active": false});
    hook(id, "AfterAgent", input)
}

#[test]
fn every_turn_is_reminded_of_the_rules_that_get_lost() {
    let dir = workspace("remind");
    start(&dir, "", &[before(10, "one")]);
    let context = result(&dir, 10)["hookSpecificOutput"]["additionalContext"].to_string();
    assert!(
        context.contains("requirement") && context.contains("unverified"),
        "{context}"
    );
}

#[test]
fn an_empty_reply_after_a_tool_call_is_asked_for_once() {
    let dir = workspace("empty");
    let read_a = |id| call(id, "read", json!({"path": "a.txt"}));
    start(
        &dir,
        "",
        &[
            before(10, "one"),
            read_a(11),
            answered(12, "[no response text]"),
            before(13, "Your last reply was empty. Answer."),
            answered(14, "[no response text]"),
            // Nothing was done in this turn.
            before(20, "two"),
            answered(21, "[no response text]"),
            before(30, "three"),
            read_a(31),
            answered(32, "done"),
        ],
    );
    assert_eq!(result(&dir, 12)["decision"], "deny");
    let reason = result(&dir, 12)["reason"].as_str().unwrap().to_string();
    assert!(reason.starts_with("Your last reply was empty"), "{reason}");
    for id in [14, 21, 32] {
        assert!(result(&dir, id)["decision"].is_null(), "{id}");
    }
}

fn sent_back(dir: &Path, id: u64) -> String {
    let answer = result(dir, id);
    match answer["decision"].as_str() {
        Some("deny") => answer["reason"].as_str().unwrap().into(),
        _ => String::new(),
    }
}

fn run(id: u64, command: &str) -> String {
    call(id, "run_command", json!({"command": command}))
}

#[test]
fn code_changed_and_never_built_is_sent_back_once() {
    let dir = workspace("gate");
    fs::write(dir.join("ws/Cargo.toml"), "[package]\n").unwrap();
    start(
        &dir,
        "",
        &[
            before(10, "change it"),
            write(11, "x.rs", "fn main() {}\n"),
            run(12, "cat x.rs"),
            after(13),
            before(
                14,
                "[gemini-rs] You changed code and have not built or tested it. ...",
            ),
            after(15),
            // Built this time.
            before(20, "again"),
            write(21, "x.rs", "fn main() { }\n"),
            run(22, "true"),
            after(23),
            // Only words changed.
            before(30, "docs"),
            write(31, "notes.md", "text\n"),
            after(32),
        ],
    );
    let reason = sent_back(&dir, 13);
    assert!(reason.contains("built or tested"), "{reason}");
    assert!(reason.contains("cargo test"), "{reason}");
    for id in [15, 23, 32] {
        assert_eq!(sent_back(&dir, id), "", "{id}");
    }
}

#[test]
fn what_is_left_to_do_comes_back_with_the_next_prompt() {
    let dir = workspace("plan");
    let plan = |id, status: &str| {
        call(
            id,
            "plan",
            json!({"requirements": ["keep the ABI"],
                   "steps": [{"text": "write the parser", "status": status}]}),
        )
    };
    let mut lines = vec![
        before(10, "make a parser, and keep the ABI"),
        plan(11, "doing"),
        before(12, "go on"),
    ];
    // Enough calls for the reminder that survives a compressed history.
    lines.extend((100..114).map(|id| call(id, "list", json!({}))));
    lines.extend([plan(20, "done"), before(21, "thanks")]);
    start(&dir, "", &lines);
    let context = |id| {
        result(&dir, id)["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap()
            .to_string()
    };
    let open = context(12);
    assert!(
        open.contains("write the parser") && open.contains("keep the ABI"),
        "{open}"
    );
    let reminded = (100..114)
        .map(|id| text(&dir, id))
        .filter(|t| t.contains("make a parser"))
        .count();
    assert_eq!(reminded, 1);
    assert!(!context(21).contains("write the parser"), "{}", context(21));
}
