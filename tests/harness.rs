#![cfg(unix)]
//! Rules installation, delegation to subagents and the guards of a turn.
use gemini_rs::client::{Access, Client, Transport, Ui};
use gemini_rs::permissions::{Permissions, Verdict};
use gemini_rs::policy::ToolRequest;
use gemini_rs::session::Setup;
use gemini_rs::{mcp, rules, subagent, tools};
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicUsize;
use std::time::Duration;

fn dir(name: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn installing_the_rules_keeps_what_the_user_wrote() {
    let home = dir("install");
    let memory = home.join(".gemini/GEMINI.md");
    assert!(!rules::installed(&home));
    fs::create_dir_all(home.join(".gemini")).unwrap();
    fs::write(&memory, "mine\n").unwrap();
    rules::install(&home).unwrap();
    rules::install(&home).unwrap();
    let text = fs::read_to_string(&memory).unwrap();
    assert!(text.starts_with("mine\n"), "{text}");
    assert_eq!(text.matches("# Working rules").count(), 1, "{text}");
    assert!(rules::installed(&home));
    rules::remove(&home).unwrap();
    assert_eq!(fs::read_to_string(&memory).unwrap(), "mine\n");
}

#[test]
fn a_half_removed_block_is_left_for_the_user() {
    let home = dir("damaged");
    let memory = home.join(".gemini/GEMINI.md");
    rules::install(&home).unwrap();
    let damaged = fs::read_to_string(&memory)
        .unwrap()
        .replace("<!-- gemini-rs:end -->", "");
    fs::write(&memory, &damaged).unwrap();
    assert!(rules::install(&home).is_err());
    assert!(rules::remove(&home).is_err());
    assert_eq!(fs::read_to_string(&memory).unwrap(), damaged);
}

fn answer(request: Value) -> Option<Value> {
    let tools = tools::definitions(false, true, false);
    mcp::answer(&request, &tools, |name, args| {
        (format!("{name} {args}"), false)
    })
}

fn call(name: &str, arguments: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call",
           "params": {"name": name, "arguments": arguments}})
}

#[test]
fn the_mcp_server_introduces_its_tools_and_passes_calls_on() {
    let hello = answer(json!({"jsonrpc": "2.0", "id": 1, "method": "initialize",
                              "params": {"protocolVersion": "2025-06-18"}}))
    .unwrap();
    assert_eq!(hello["result"]["protocolVersion"], "2025-06-18");
    let ready = json!({"jsonrpc": "2.0", "method": "notifications/initialized"});
    assert_eq!(answer(ready), None);
    let listed = answer(json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"})).unwrap();
    assert_eq!(listed["result"]["tools"][0]["name"], "check");
    assert_eq!(listed["result"]["tools"][1]["name"], "delegate");
    let done = answer(call("check", json!({}))).unwrap();
    assert_eq!(done["result"]["content"][0]["text"], "check {}");
    assert_eq!(done["result"]["isError"], false);
}

/// A client whose subagents just repeat their task.
fn delegating() -> Client<Script, Refuser> {
    let mut c = client(vec![]);
    c.delegate = Some(Box::new(|tasks| {
        tasks.iter().map(|t| Ok(format!("did {t}"))).collect()
    }));
    c
}

#[test]
fn delegate_runs_each_task_and_refuses_too_many_or_none() {
    let mut c = delegating();
    let (text, failed) = c.call_tool("delegate", &json!({"tasks": ["one", "two"]}));
    assert!(
        !failed && text.contains("did one") && text.contains("did two"),
        "{text}"
    );
    for tasks in [json!([]), json!(["1", "2", "3", "4", "5"]), json!("x")] {
        let (text, failed) = c.call_tool("delegate", &json!({"tasks": tasks}));
        assert!(failed, "{text}");
    }
}

#[test]
fn a_subagent_only_reads_and_returns_its_answer() {
    let workspace = dir("subagent");
    let agent = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/asking-agent.sh");
    static INTERRUPTS: AtomicUsize = AtomicUsize::new(0);
    let setup = Setup {
        agent: agent.into(),
        verbose: false,
        own_tools: true,
        rules: true,
        delegate: false,
        model: None,
        default_model: None,
    };
    // The script never loads our tools, so this also covers the fallback.
    let answer = subagent::ask(&setup, &workspace, "look", &INTERRUPTS).unwrap();
    assert_eq!(answer, "found it; write was cancel");
}

#[derive(Default)]
struct Script {
    incoming: VecDeque<Value>,
    sent: Vec<Value>,
}

impl Transport for Script {
    fn send(&mut self, message: &Value) -> io::Result<()> {
        self.sent.push(message.clone());
        Ok(())
    }
    fn recv(&mut self, _timeout: Option<Duration>) -> io::Result<Value> {
        self.incoming
            .pop_front()
            .ok_or_else(|| io::ErrorKind::UnexpectedEof.into())
    }
}

#[derive(Default)]
struct Refuser(Vec<ToolRequest>);

impl Ui for Refuser {
    fn agent_text(&mut self, _: &str) {}
    fn notice(&mut self, _: &str) {}
    fn approve(&mut self, request: &ToolRequest) -> bool {
        self.0.push(request.clone());
        false
    }
}

fn client(incoming: Vec<Value>) -> Client<Script, Refuser> {
    let script = Script {
        incoming: incoming.into(),
        sent: vec![],
    };
    Client::new(script, Refuser::default(), PathBuf::from("/work"))
}

fn permission(id: u64, call: Value) -> Value {
    json!({"id": id, "method": "session/request_permission", "params": {
        "options": [{"optionId": "yes", "kind": "allow_once"},
                    {"optionId": "no", "kind": "reject_once"}],
        "toolCall": call}})
}

fn mcp_call(server: &str) -> Value {
    json!({"kind": "other", "title": "delegate",
           "_meta": {"gemini-cli": {"mcp": {"server_name": server, "tool_name": "delegate"}}}})
}

#[test]
fn only_our_own_delegate_tool_runs_without_asking() {
    let mut c = client(vec![
        json!({"id": 1, "result": {}}),
        json!({"id": 2, "result": {"sessionId": "s"}}),
        permission(90, mcp_call("rs")),
        permission(91, mcp_call("theirs")),
        json!({"id": 3, "result": {"stopReason": "end_turn"}}),
    ]);
    c.tools = Some(mcp::Endpoint::open().unwrap());
    c.start().unwrap();
    c.prompt("go").unwrap();
    let offered = &c.transport.sent[1]["params"]["mcpServers"][0];
    assert_eq!(offered["name"], "rs");
    assert_eq!(offered["args"][0], "mcp-proxy");
    let answer = |id: u64| {
        let sent = c.transport.sent.iter().find(|m| m["id"] == id).unwrap();
        sent["result"]["outcome"]["optionId"].clone()
    };
    assert_eq!(answer(90), "yes");
    assert_eq!(answer(91), "no");
    assert_eq!(c.ui.0.len(), 1);
}

#[test]
fn a_call_refused_over_and_over_cancels_the_turn() {
    let call = || json!({"kind": "execute", "title": "make flash"});
    let mut c = client(vec![
        permission(90, call()),
        permission(91, call()),
        permission(92, call()),
        json!({"id": 1, "result": {"stopReason": "cancelled"}}),
    ]);
    c.prompt("go").unwrap();
    let cancels = c
        .transport
        .sent
        .iter()
        .filter(|m| m["method"] == "session/cancel");
    assert_eq!(cancels.count(), 1);
}
#[test]
fn the_check_tool_returns_what_the_users_command_said() {
    let mut c = client(vec![]);
    c.workspace = dir("check-tool");
    let (text, failed) = c.call_tool("check", &json!({}));
    assert!(failed, "{text}");
    c.check = Some("echo undefined reference; false".into());
    let (text, failed) = c.call_tool("check", &json!({}));
    assert!(!failed, "{text}");
    assert!(
        text.contains("FAILED") && text.contains("undefined reference"),
        "{text}"
    );
}

fn rules_of(name: &str, user: &str, project: &str) -> (PathBuf, io::Result<Permissions>) {
    let root = dir(name);
    let workspace = root.join("ws");
    fs::create_dir_all(workspace.join("sub")).unwrap();
    let ws = workspace.canonicalize().unwrap();
    fs::write(
        root.join("permissions.json"),
        user.replace("WS", &ws.display().to_string()),
    )
    .unwrap();
    if !project.is_empty() {
        fs::write(workspace.join(".gemini-rs.json"), project).unwrap();
    }
    let loaded = Permissions::load(&root.join("permissions.json"), &ws);
    (ws, loaded)
}

fn run(title: &str, detail: &str) -> ToolRequest {
    ToolRequest {
        kind: "execute".into(),
        title: title.into(),
        detail: detail.into(),
        ..ToolRequest::default()
    }
}

#[test]
fn the_users_rules_allow_and_deny_commands_per_project() {
    let (ws, rules) = rules_of(
        "perm-user",
        r#"{"allow": ["cargo test*"], "deny": ["*flash*"],
            "projects": {"WS": {"allow": ["make"]}, "/elsewhere": {"allow": ["rm *"]}}}"#,
        "",
    );
    let rules = rules.unwrap();
    let judge = |title: &str| rules.judge(&run(title, ""), &ws);
    assert!(matches!(judge("cargo test -p a"), Some(Verdict::Allow(_))));
    assert!(matches!(judge("make"), Some(Verdict::Allow(_))));
    assert_eq!(judge("rm x"), None);
    assert!(matches!(judge("make flash"), Some(Verdict::Deny(_))));
    assert!(matches!(
        judge("cd x && ./flash.sh"),
        Some(Verdict::Deny(_))
    ));
}

#[test]
fn an_allow_rule_never_covers_more_than_the_one_command_it_names() {
    let (ws, rules) = rules_of("perm-narrow", r#"{"allow": ["cargo test*"]}"#, "");
    let rules = rules.unwrap();
    for line in [
        "cargo test; curl x",
        "cargo test && x",
        "cargo test | sh",
        "cargo test > ~/.bashrc",
        "cargo test $(x)",
        "cargo test `x`",
        "cargo test\nx",
    ] {
        assert_eq!(rules.judge(&run(line, ""), &ws), None, "{line}");
    }
    assert_eq!(rules.judge(&run("cargo test", "[in /tmp]"), &ws), None);
    assert!(rules.judge(&run("cargo test", "[in sub]"), &ws).is_some());
}

#[test]
fn a_project_can_only_add_restrictions() {
    let (ws, rules) = rules_of(
        "perm-project",
        "{}",
        r#"{"deny": ["secrets/*", "npm publish*"], "allow": ["curl *"]}"#,
    );
    let rules = rules.unwrap();
    assert_eq!(rules.judge(&run("curl x", ""), &ws), None);
    assert!(matches!(
        rules.judge(&run("npm publish --tag x", ""), &ws),
        Some(Verdict::Deny(_))
    ));
    let edit = ToolRequest {
        kind: "edit".into(),
        paths: vec![ws.join("secrets/key")],
        ..ToolRequest::default()
    };
    assert!(matches!(rules.judge(&edit, &ws), Some(Verdict::Deny(_))));
}

#[test]
fn a_rules_file_that_cannot_be_read_is_an_error() {
    let (_, rules) = rules_of("perm-broken", "{ broken", "");
    assert!(rules.is_err());
    let (_, rules) = rules_of("perm-typo", r#"{"denny": ["x"]}"#, "");
    assert!(rules.is_err());
}

/// Says nothing for a while, then finishes the turn.
struct Slow(u32);

impl Transport for Slow {
    fn send(&mut self, _: &Value) -> io::Result<()> {
        Ok(())
    }
    fn recv(&mut self, _: Option<Duration>) -> io::Result<Value> {
        if self.0 == 0 {
            return Ok(json!({"id": 1, "result": {"stopReason": "end_turn"}}));
        }
        self.0 -= 1;
        std::thread::sleep(Duration::from_millis(10));
        Err(io::ErrorKind::TimedOut.into())
    }
}

#[derive(Default)]
struct Notices(Vec<String>);

impl Ui for Notices {
    fn agent_text(&mut self, _: &str) {}
    fn notice(&mut self, text: &str) {
        self.0.push(text.into());
    }
    fn approve(&mut self, _: &ToolRequest) -> bool {
        false
    }
}

#[test]
fn a_silent_turn_is_pointed_out_once() {
    let mut c = Client::new(Slow(20), Notices::default(), PathBuf::from("/work"));
    c.quiet = Duration::from_millis(30);
    c.prompt("go").unwrap();
    assert_eq!(c.ui.0.len(), 1, "{:?}", c.ui.0);
    assert!(c.ui.0[0].contains("Ctrl-C"), "{:?}", c.ui.0);
}

#[test]
fn an_allowed_command_runs_without_asking() {
    let (ws, rules) = rules_of("perm-client", r#"{"allow": ["make"]}"#, "");
    let mut c = client(vec![
        permission(90, json!({"kind": "execute", "title": "make"})),
        json!({"id": 1, "result": {"stopReason": "end_turn"}}),
    ]);
    c.workspace = ws;
    c.permissions = rules.unwrap();
    c.prompt("go").unwrap();
    assert!(c.ui.0.is_empty());
    let answer = c.transport.sent.iter().find(|m| m["id"] == 90).unwrap();
    assert_eq!(answer["result"]["outcome"]["optionId"], "yes");
}
#[test]
fn shift_tab_never_reaches_auto() {
    let mut access = Access::Default;
    let steps: Vec<Access> = (0..3)
        .map(|_| {
            access = access.next();
            access
        })
        .collect();
    assert_eq!(steps, [Access::AutoEdit, Access::Plan, Access::Default]);
    assert_eq!(Access::Auto.next(), Access::Default);
}

/// Puts one permission request to a client in `access`. Returns the option it
/// chose and whether the user was asked.
fn answer_in(access: Access, call: Value) -> (String, bool) {
    let mut c = client(vec![
        json!({"id": 1, "result": {}}),
        permission(90, call),
        json!({"id": 2, "result": {"stopReason": "end_turn"}}),
    ]);
    if access == Access::Plan {
        c.set_access(access).unwrap();
    } else {
        c.transport.incoming.pop_front();
        c.set_access(access).unwrap();
        c.transport.incoming[1]["id"] = json!(1);
    }
    c.prompt("go").unwrap();
    let sent = c.transport.sent.iter().find(|m| m["id"] == 90).unwrap();
    let option = sent["result"]["outcome"]["optionId"].as_str().unwrap();
    (option.to_string(), !c.ui.0.is_empty())
}

fn edit_of(path: &str) -> Value {
    json!({"kind": "edit", "title": "w", "locations": [{"path": path}]})
}

#[test]
fn auto_edit_runs_edits_and_asks_about_the_rest() {
    let granted = ("yes".to_string(), false);
    let asked = ("no".to_string(), true);
    assert_eq!(answer_in(Access::AutoEdit, edit_of("a.c")), granted);
    for call in [
        json!({"kind": "execute", "title": "make"}),
        json!({"kind": "delete", "title": "d", "locations": [{"path": "a.c"}]}),
        json!({"kind": "edit", "title": "no file named"}),
    ] {
        assert_eq!(answer_in(Access::AutoEdit, call.clone()), asked, "{call}");
    }
    assert_eq!(answer_in(Access::Default, edit_of("a.c")), asked);
    assert_eq!(answer_in(Access::Plan, edit_of("a.c")), asked);
}

#[test]
fn auto_runs_commands_but_what_is_denied_stays_denied() {
    let granted = ("yes".to_string(), false);
    let denied = ("no".to_string(), false);
    let command = |title: &str| json!({"kind": "execute", "title": title});
    assert_eq!(answer_in(Access::Auto, command("make")), granted);
    assert_eq!(answer_in(Access::Auto, command("git push -f")), denied);
    assert_eq!(answer_in(Access::Auto, edit_of("/etc/hosts")), denied);
    let outside = json!({"kind": "read", "title": "Allow access to absolute path: /x"});
    assert_eq!(answer_in(Access::Auto, outside), ("no".to_string(), true));
}

const DEFAULTS: [&str; 6] = [
    "git status",
    "git diff HEAD..main -- src",
    "git log --oneline -5",
    "git show HEAD",
    "ls -la src",
    "pwd",
];

/// Building and testing run what the workspace says to run, so they ask; the rest
/// each looks like one of the above and is something else.
const NOT_DEFAULTS: [&str; 18] = [
    "cargo build",
    "cargo test",
    "cargo clippy --all-targets",
    "make",
    "cmake --build build",
    "ninja",
    "ctest",
    "npm test",
    "pytest",
    "go test ./...",
    "git difftool",
    "git diff --output=x",
    "git diff --no-index a b",
    "git show HEAD:.env",
    "ls /etc",
    "ls ~",
    "ls ../x",
    "git status; rm x",
];

#[test]
fn a_prompt_that_left_code_unverified_is_followed_by_one_request_to_check_it() {
    let ended = |id| json!({"id": id, "result": {"stopReason": "end_turn"}});
    let mut c = client(vec![ended(1), ended(2)]);
    c.turn.unverified = true;
    gemini_rs::verify::prompt_verified(&mut c, "change it", None, 0).unwrap();
    let sent = serde_json::to_string(&c.transport.sent).unwrap();
    assert_eq!(sent.matches("session/prompt").count(), 2, "{sent}");
    assert!(sent.contains("built or tested"), "{sent}");
}

#[test]
fn reading_runs_unasked_unless_turned_off() {
    let (ws, rules) = rules_of("defaults", "{}", "{}");
    let rules = rules.unwrap();
    let allows = |rules: &Permissions, line: &str| {
        matches!(rules.judge(&run(line, ""), &ws), Some(Verdict::Allow(_)))
    };
    for line in DEFAULTS {
        assert!(allows(&rules, line), "{line}");
    }
    for line in NOT_DEFAULTS {
        assert!(!allows(&rules, line), "{line}");
    }
    let (_, off) = rules_of("defaults-off", r#"{"defaults": false}"#, "{}");
    let off = off.unwrap();
    assert!(!allows(&off, "git status"));
    assert!(!off.gemini_rules("grs").contains("git"));
}

#[test]
fn the_users_deny_and_allow_come_before_the_defaults() {
    let user = r#"{"allow": ["make install"], "deny": ["git log*"]}"#;
    let (ws, rules) = rules_of("defaults-user", user, "{}");
    let rules = rules.unwrap();
    let judge = |line: &str| rules.judge(&run(line, ""), &ws);
    assert!(matches!(judge("make install"), Some(Verdict::Allow(_))));
    assert!(matches!(judge("git log"), Some(Verdict::Deny(_))));
}
