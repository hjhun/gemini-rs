use gemini_rs::client::{Client, Transport, Ui};
use gemini_rs::policy::ToolRequest;
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::io;
use std::path::PathBuf;
use std::time::Duration;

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
struct Recorder {
    text: String,
    notices: Vec<String>,
    asked: Vec<ToolRequest>,
    answer: bool,
}

impl Ui for Recorder {
    fn agent_text(&mut self, text: &str) {
        self.text.push_str(text);
    }
    fn notice(&mut self, text: &str) {
        self.notices.push(text.into());
    }
    fn approve(&mut self, request: &ToolRequest) -> bool {
        self.asked.push(request.clone());
        self.answer
    }
}

fn client(incoming: Vec<Value>, answer: bool) -> Client<Script, Recorder> {
    Client::new(
        Script {
            incoming: incoming.into(),
            sent: vec![],
        },
        Recorder {
            answer,
            ..Recorder::default()
        },
        PathBuf::from("/work"),
    )
}

fn reply(id: u64, result: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "result": result})
}

fn session(mode: &str) -> Value {
    reply(
        2,
        json!({"sessionId": "s1", "modes": {"currentModeId": mode}}),
    )
}

fn permission(command: &str) -> Value {
    json!({"jsonrpc": "2.0", "id": 90, "method": "session/request_permission", "params": {
        "sessionId": "s1",
        "options": [
            {"optionId": "proceed_always", "kind": "allow_always", "name": "Always"},
            {"optionId": "proceed_once", "kind": "allow_once", "name": "Allow"},
            {"optionId": "cancel", "kind": "reject_once", "name": "Reject"},
        ],
        "toolCall": {"toolCallId": "t1", "kind": "execute", "title": command},
    }})
}

/// Runs one turn in which the agent asks for permission once, and returns the
/// client's answer to it.
fn answer_to(command: &str, approve: bool) -> (Value, Recorder) {
    let mut c = client(
        vec![
            reply(1, json!({"protocolVersion": 1})),
            session("default"),
            permission(command),
            reply(3, json!({"stopReason": "end_turn"})),
        ],
        approve,
    );
    c.start().unwrap();
    assert_eq!(c.prompt("go").unwrap(), "end_turn");
    let answer = c
        .transport
        .sent
        .iter()
        .find(|m| m["id"] == 90)
        .expect("no answer");
    (answer["result"]["outcome"].clone(), c.ui)
}

#[test]
fn starts_a_session_in_the_workspace() {
    let mut c = client(
        vec![reply(1, json!({"protocolVersion": 1})), session("default")],
        false,
    );
    c.start().unwrap();
    let sent = &c.transport.sent;
    assert_eq!(sent.len(), 2);
    assert_eq!(sent[0]["method"], "initialize");
    assert_eq!(sent[1]["method"], "session/new");
    assert_eq!(sent[1]["params"]["cwd"], "/work");
}

#[test]
fn forces_default_approval_mode() {
    let mut c = client(
        vec![
            reply(1, json!({"protocolVersion": 1})),
            session("yolo"),
            reply(3, json!({})),
        ],
        false,
    );
    c.start().unwrap();
    assert_eq!(c.transport.sent[2]["method"], "session/set_mode");
    assert_eq!(c.transport.sent[2]["params"]["modeId"], "default");
}

#[test]
fn refuses_to_start_if_the_mode_cannot_be_reset() {
    let mut c = client(
        vec![
            reply(1, json!({"protocolVersion": 1})),
            session("yolo"),
            json!({"jsonrpc": "2.0", "id": 3, "error": {"code": -32603, "message": "no"}}),
        ],
        false,
    );
    assert!(c.start().is_err());
}

#[test]
fn streams_agent_text_from_updates() {
    let chunk = |t: &str| {
        json!({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": "s1",
            "update": {"sessionUpdate": "agent_message_chunk",
                       "content": {"type": "text", "text": t}}}})
    };
    let mut c = client(
        vec![
            reply(1, json!({"protocolVersion": 1})),
            session("default"),
            chunk("Hel"),
            chunk("lo"),
            reply(3, json!({"stopReason": "end_turn"})),
        ],
        false,
    );
    c.start().unwrap();
    c.prompt("hi").unwrap();
    assert_eq!(c.ui.text, "Hello");
    assert_eq!(c.transport.sent[2]["params"]["prompt"][0]["text"], "hi");
}

#[test]
fn approval_selects_allow_once_never_allow_always() {
    let (outcome, ui) = answer_to("cargo test", true);
    assert_eq!(
        outcome,
        json!({"outcome": "selected", "optionId": "proceed_once"})
    );
    assert_eq!(ui.asked[0].title, "cargo test");
}

#[test]
fn rejection_selects_reject_once() {
    let (outcome, _) = answer_to("cargo test", false);
    assert_eq!(
        outcome,
        json!({"outcome": "selected", "optionId": "cancel"})
    );
}

#[test]
fn denied_command_is_rejected_without_asking() {
    let (outcome, ui) = answer_to("git push --force", true);
    assert_eq!(
        outcome,
        json!({"outcome": "selected", "optionId": "cancel"})
    );
    assert!(ui.asked.is_empty());
    assert!(
        ui.notices.iter().any(|n| n.contains("git push --force")),
        "{:?}",
        ui.notices
    );
}

#[test]
fn unsupported_agent_requests_get_an_error_reply() {
    let mut c = client(
        vec![
            reply(1, json!({"protocolVersion": 1})),
            session("default"),
            json!({"jsonrpc": "2.0", "id": 91, "method": "fs/read_text_file", "params": {}}),
            reply(3, json!({"stopReason": "end_turn"})),
        ],
        false,
    );
    c.start().unwrap();
    c.prompt("go").unwrap();
    let answer = c
        .transport
        .sent
        .iter()
        .find(|m| m["id"] == 91)
        .expect("no answer");
    assert_eq!(answer["error"]["code"], -32601);
}

#[test]
fn hides_the_agents_mode_change_notice() {
    let chunk = |t: &str| {
        json!({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": "s1",
            "update": {"sessionUpdate": "agent_message_chunk",
                       "content": {"type": "text", "text": t}}}})
    };
    let mut c = client(
        vec![
            reply(1, json!({"protocolVersion": 1})),
            session("default"),
            chunk("[MODE_UPDATE] default"),
            chunk("answer"),
            reply(3, json!({"stopReason": "end_turn"})),
        ],
        false,
    );
    c.start().unwrap();
    c.prompt("hi").unwrap();
    assert_eq!(c.ui.text, "answer");
}
