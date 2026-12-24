#![cfg(unix)]
//! `gemini-rs doctor`: does the installed gemini-cli still give the model our
//! tools, prompt and skills?
use gemini_rs::doctor::{self, FakeApi, PROMPT_MARK, SKILL_MARK};
use serde_json::{Value, json};
use std::io::{Read, Write};
use std::net::TcpStream;
use std::process::Command;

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

fn request(extra: &[&str], missing: &str, prompt: &str) -> Value {
    let names = OURS
        .iter()
        .filter(|n| **n != missing)
        .map(|n| format!("mcp_grs_{n}"))
        .chain(["web_fetch".to_string(), "activate_skill".to_string()])
        .chain(extra.iter().map(|n| n.to_string()));
    let declared: Vec<Value> = names.map(|name| json!({"name": name})).collect();
    json!({
        "tools": [{"functionDeclarations": declared}],
        "systemInstruction": {"parts": [{"text": prompt}]},
    })
}

fn failures(body: &Value) -> Vec<String> {
    doctor::judge(body, "grs")
        .into_iter()
        .filter(|f| !f.ok)
        .map(|f| f.what)
        .collect()
}

fn good_prompt() -> String {
    format!("{PROMPT_MARK} {SKILL_MARK}")
}

#[test]
fn a_request_with_our_tools_prompt_and_skills_passes() {
    assert_eq!(failures(&request(&[], "", &good_prompt())), [""; 0]);
}

#[test]
fn each_way_gemini_can_drift_is_named() {
    let good = good_prompt();
    for (body, named) in [
        (
            request(&["run_shell_command"], "", &good),
            "run_shell_command",
        ),
        (request(&["apply_patch"], "", &good), "apply_patch"),
        (request(&[], "edit", &good), "edit"),
        (request(&[], "", SKILL_MARK), "system prompt"),
        (request(&[], "", PROMPT_MARK), "skill"),
        (
            request(&[], "", &format!("{good} ${{AgentSkills}}")),
            "skill",
        ),
    ] {
        let failed = failures(&body);
        assert_eq!(failed.len(), 1, "{named}: {failed:?}");
        assert!(failed[0].contains(named), "{named}: {failed:?}");
    }
}

fn post(api: &FakeApi, body: &Value) -> String {
    let address = api.url().strip_prefix("http://").unwrap().to_string();
    let mut stream = TcpStream::connect(address).unwrap();
    let body = body.to_string();
    write!(
        stream,
        "POST /v1beta/models/m:streamGenerateContent?alt=sse HTTP/1.1\r\n\
         Host: x\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    )
    .unwrap();
    let mut reply = String::new();
    stream.read_to_string(&mut reply).unwrap();
    reply
}

#[test]
fn the_fake_api_asks_for_one_read_and_keeps_what_it_is_told() {
    let api = FakeApi::start("probe.txt").unwrap();
    let mut body = request(&[], "", &good_prompt());
    body["contents"] = json!([{"role": "user", "parts": [{"text": "go"}]}]);
    assert!(post(&api, &body).contains(r#""name":"mcp_grs_read""#));
    body["contents"] = json!([{"role": "user", "parts": [
        {"functionResponse": {"name": "mcp_grs_read", "response": {"output": "x"}}}]}]);
    let reply = post(&api, &body);
    assert!(
        !reply.contains("functionCall") && reply.contains("done"),
        "{reply}"
    );
    assert_eq!(api.requests().len(), 2);
}

#[test]
fn doctor_fails_when_gemini_cannot_be_run() {
    let out = Command::new(env!("CARGO_BIN_EXE_gemini-rs"))
        .args(["doctor", "--agent-path", "/bin/false"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let shown = String::from_utf8_lossy(&out.stdout);
    assert!(
        shown.contains("FAIL") && shown.contains("--gemini-tools"),
        "{out:?}"
    );
}

#[test]
fn the_fake_api_can_ask_for_one_call_after_another() {
    let api = FakeApi::scripted(vec![
        ("run_command", json!({"command": "first"})),
        ("run_command", json!({"command": "second"})),
    ])
    .unwrap();
    let mut body = request(&[], "", &good_prompt());
    let answered = json!({"functionResponse": {"name": "x", "response": {}}});
    for (turns, expected) in [(0, "first"), (1, "second"), (2, "done")] {
        let parts: Vec<Value> = (0..turns).map(|_| answered.clone()).collect();
        body["contents"] = json!([{"role": "user", "parts": parts}]);
        let reply = post(&api, &body);
        assert!(reply.contains(expected), "{turns}: {reply}");
    }
}

#[test]
fn a_tool_the_prompt_names_but_the_model_does_not_get_is_reported() {
    let prompt = format!("{} use mcp_grs_read, then mcp_grs_grep.", good_prompt());
    let found = failures(&request(&[], "", &prompt));
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(found[0].contains("mcp_grs_grep"), "{found:?}");
    assert!(!found[0].contains("mcp_grs_read"), "{found:?}");
}
