#![cfg(unix)]
//! Rules installation, delegation to subagents and the guards of a turn.
use gemini_rs::client::{Client, McpServer, Transport, Ui};
use gemini_rs::policy::ToolRequest;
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
    static INTERRUPTS: AtomicUsize = AtomicUsize::new(0);
    let input: String = requests.iter().map(|r| format!("{r}\n")).collect();
    let mut output = Vec::new();
    let work = |tasks: &[String]| tasks.iter().map(|t| Ok(format!("did {t}"))).collect();
    mcp::serve(io::Cursor::new(input), &mut output, &INTERRUPTS, work).unwrap();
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
