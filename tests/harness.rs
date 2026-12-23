#![cfg(unix)]
//! Rules installation, delegation to subagents and the guards of a turn.
use gemini_rs::client::{Access, Client, McpServer, Transport, Ui};
use gemini_rs::permissions::{Permissions, Verdict};
use gemini_rs::policy::ToolRequest;
use gemini_rs::verify::Check;
use gemini_rs::{mcp, rules, subagent};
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

fn serve(requests: &[Value]) -> Vec<Value> {
    serve_with(requests, Some("make"))
}

fn serve_with(requests: &[Value], command: Option<&'static str>) -> Vec<Value> {
    static INTERRUPTS: AtomicUsize = AtomicUsize::new(0);
    let input: String = requests.iter().map(|r| format!("{r}\n")).collect();
    let mut output = Vec::new();
    let work = |tasks: &[String]| tasks.iter().map(|t| Ok(format!("did {t}"))).collect();
    let check = move || {
        Ok(command.map(|command| Check {
            ok: false,
            output: format!("{command}: undefined reference"),
        }))
    };
    let tools = mcp::Tools {
        delegate: Some(&work),
        check: &check,
    };
    mcp::serve(io::Cursor::new(input), &mut output, &INTERRUPTS, &tools).unwrap();
    String::from_utf8(output)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

#[test]
fn the_mcp_server_offers_delegate_and_runs_it() {
    let out = serve(&[
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize",
               "params": {"protocolVersion": "2025-06-18"}}),
        json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
        json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}),
        json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call",
               "params": {"name": "delegate", "arguments": {"tasks": ["one", "two"]}}}),
    ]);
    assert_eq!(out.len(), 3, "{out:?}");
    assert_eq!(out[0]["result"]["protocolVersion"], "2025-06-18");
    assert_eq!(out[1]["result"]["tools"][0]["name"], "delegate");
    let text = out[2]["result"]["content"][0]["text"].as_str().unwrap();
    assert!(
        text.contains("did one") && text.contains("did two"),
        "{text}"
    );
}

#[test]
fn delegate_refuses_too_many_or_no_tasks() {
    for tasks in [json!([]), json!(["1", "2", "3", "4", "5"]), json!("x")] {
        let out = serve(&[json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {"name": "delegate", "arguments": {"tasks": tasks}}})]);
        assert_eq!(out[0]["result"]["isError"], true, "{out:?}");
    }
}

#[test]
fn a_subagent_only_reads_and_returns_its_answer() {
    let workspace = dir("subagent");
    let agent = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/asking-agent.sh");
    static INTERRUPTS: AtomicUsize = AtomicUsize::new(0);
    let answer = subagent::ask(agent, &workspace, None, "look", &INTERRUPTS).unwrap();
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
        permission(90, mcp_call("ours")),
        permission(91, mcp_call("theirs")),
        json!({"id": 3, "result": {"stopReason": "end_turn"}}),
    ]);
    c.mcp = Some(McpServer {
        name: "ours".into(),
        command: "gemini-rs".into(),
        args: vec!["mcp".into()],
        env: vec![("A".into(), "b".into())],
    });
    c.start().unwrap();
    c.prompt("go").unwrap();
    let offered = &c.transport.sent[1]["params"]["mcpServers"][0];
    assert_eq!(offered["name"], "ours");
    assert_eq!(offered["env"][0], json!({"name": "A", "value": "b"}));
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
fn check_call() -> Value {
    json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
           "params": {"name": "check", "arguments": {}}})
}

#[test]
fn the_check_tool_returns_what_the_users_command_said() {
    let out = serve(&[check_call()]);
    let text = out[0]["result"]["content"][0]["text"].as_str().unwrap();
    assert!(
        text.contains("FAILED") && text.contains("make: undefined"),
        "{text}"
    );
    let out = serve_with(&[check_call()], None);
    assert_eq!(out[0]["result"]["isError"], true, "{out:?}");
    let listed = serve(&[json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"})]);
    assert_eq!(listed[0]["result"]["tools"][1]["name"], "check");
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
