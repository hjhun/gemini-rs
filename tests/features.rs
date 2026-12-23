use gemini_rs::client::{Client, Transport, Ui};
use gemini_rs::policy::{FileDiff, ToolRequest};
use gemini_rs::verify::{Check, prompt_verified};
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::io;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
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
    user: String,
    notices: Vec<String>,
    asked: Vec<ToolRequest>,
}

impl Ui for Recorder {
    fn agent_text(&mut self, text: &str) {
        self.text.push_str(text);
    }
    fn user_text(&mut self, text: &str) {
        self.user.push_str(text);
    }
    fn notice(&mut self, text: &str) {
        self.notices.push(text.into());
    }
    fn approve(&mut self, request: &ToolRequest) -> bool {
        self.asked.push(request.clone());
        true
    }
}

fn reply(id: u64, result: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "result": result})
}

fn update(update: Value) -> Value {
    json!({"jsonrpc": "2.0", "method": "session/update",
           "params": {"sessionId": "s1", "update": update}})
}

fn permission(call: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": 90, "method": "session/request_permission", "params": {
        "options": [{"optionId": "proceed_once", "kind": "allow_once"},
                    {"optionId": "cancel", "kind": "reject_once"}],
        "toolCall": call,
    }})
}

fn started(incoming: Vec<Value>) -> Client<Script, Recorder> {
    let mut all = vec![
        reply(1, json!({"protocolVersion": 1})),
        reply(
            2,
            json!({"sessionId": "s1", "modes": {"currentModeId": "default"},
            "models": {"currentModelId": "auto",
                       "availableModels": [{"modelId": "auto"}, {"modelId": "pro"}]}}),
        ),
    ];
    all.extend(incoming);
    let script = Script {
        incoming: all.into(),
        sent: vec![],
    };
    let mut client = Client::new(script, Recorder::default(), PathBuf::from("/work"));
    client.start().unwrap();
    client
}

fn done(id: u64) -> Value {
    reply(id, json!({"stopReason": "end_turn"}))
}

fn sent<'a>(client: &'a Client<Script, Recorder>, method: &str) -> Vec<&'a Value> {
    client
        .transport
        .sent
        .iter()
        .filter(|m| m["method"] == method)
        .collect()
}

#[test]
fn approval_requests_carry_the_diff() {
    let call = json!({"toolCallId": "t", "kind": "edit", "title": "Writing to a.c", "content": [
        {"type": "diff", "path": "a.c", "oldText": "int a;\n", "newText": "int b;\n"}]});
    let mut c = started(vec![permission(call), done(3)]);
    c.prompt("go").unwrap();
    let expected = FileDiff {
        path: "a.c".into(),
        old: "int a;\n".into(),
        new: "int b;\n".into(),
    };
    assert_eq!(c.ui.asked[0].diffs, vec![expected]);
}

#[test]
fn records_session_models_commands_and_usage() {
    let mut c = started(vec![
        update(json!({"sessionUpdate": "available_commands_update",
            "availableCommands": [{"name": "memory show", "description": "Show memory"}]})),
        update(json!({"sessionUpdate": "usage_update", "used": 1200, "size": 1000000})),
        reply(
            3,
            json!({"stopReason": "end_turn",
            "usage": {"inputTokens": 1000, "outputTokens": 200}}),
        ),
    ]);
    c.prompt("go").unwrap();
    assert_eq!(c.info.session, "s1");
    assert_eq!(c.info.model, "auto");
    assert_eq!(c.info.models, ["auto", "pro"]);
    assert_eq!(
        c.info.commands,
        [("memory show".to_string(), "Show memory".to_string())]
    );
    assert_eq!(c.info.context, Some((1200, 1_000_000)));
    assert_eq!(c.info.tokens, Some((1000, 200)));
}

#[test]
fn switches_model() {
    let mut c = started(vec![reply(3, json!({}))]);
    c.set_model("pro").unwrap();
    assert_eq!(sent(&c, "session/set_model")[0]["params"]["modelId"], "pro");
    assert_eq!(c.info.model, "pro");
}

#[test]
fn allows_plan_mode_but_no_mode_that_skips_approvals() {
    let mut c = started(vec![reply(3, json!({}))]);
    c.set_mode("plan").unwrap();
    assert_eq!(sent(&c, "session/set_mode")[0]["params"]["modeId"], "plan");
    for mode in ["yolo", "autoEdit"] {
        assert!(c.set_mode(mode).is_err(), "{mode}");
    }
    assert_eq!(sent(&c, "session/set_mode").len(), 1);
}

#[test]
fn resumes_a_session_replaying_it_and_resetting_the_mode() {
    let mut c = started(vec![
        update(json!({"sessionUpdate": "user_message_chunk",
                      "content": {"type": "text", "text": "old question"}})),
        update(json!({"sessionUpdate": "agent_message_chunk",
                      "content": {"type": "text", "text": "old answer"}})),
        reply(3, json!({"modes": {"currentModeId": "yolo"}})),
        reply(4, json!({})),
    ]);
    c.resume("abc").unwrap();
    assert_eq!(sent(&c, "session/load")[0]["params"]["sessionId"], "abc");
    assert_eq!(
        sent(&c, "session/set_mode")[0]["params"]["sessionId"],
        "abc"
    );
    assert_eq!(c.info.session, "abc");
    assert_eq!(c.ui.user, "old question");
    assert_eq!(c.ui.text, "old answer");
}

#[test]
fn an_interrupt_cancels_the_turn_and_approves_nothing() {
    static INTERRUPTS: AtomicUsize = AtomicUsize::new(0);
    let call = json!({"toolCallId": "t", "kind": "execute", "title": "make"});
    let mut c = started(vec![
        permission(call),
        reply(3, json!({"stopReason": "cancelled"})),
    ]);
    c.interrupts = &INTERRUPTS;
    INTERRUPTS.store(1, Ordering::SeqCst);
    assert_eq!(c.prompt("go").unwrap(), "cancelled");
    assert_eq!(sent(&c, "session/cancel").len(), 1);
    assert!(c.ui.asked.is_empty());
    let answer = c.transport.sent.iter().find(|m| m["id"] == 90).unwrap();
    assert_eq!(answer["result"]["outcome"]["outcome"], "cancelled");
}

#[test]
fn adds_the_preamble_once_and_never_to_slash_commands() {
    let mut c = started(vec![done(3), done(4), done(5)]);
    c.preamble = Some("GUIDE".into());
    c.prompt("/memory show").unwrap();
    c.prompt("first").unwrap();
    c.prompt("second").unwrap();
    let prompts: Vec<_> = sent(&c, "session/prompt")
        .iter()
        .map(|m| m["params"]["prompt"].clone())
        .collect();
    assert_eq!(prompts[0].as_array().unwrap().len(), 1);
    assert_eq!(prompts[1][0]["text"], "GUIDE");
    assert_eq!(prompts[1][1]["text"], "first");
    assert_eq!(prompts[2].as_array().unwrap().len(), 1);
}

fn edited() -> Value {
    update(json!({"sessionUpdate": "tool_call_update", "status": "completed", "kind": "edit"}))
}

fn checks(results: &'static [bool]) -> impl FnMut() -> io::Result<Check> {
    let mut results = results.iter();
    move || {
        let ok = *results.next().expect("checked too often");
        Ok(Check {
            ok,
            output: "undefined reference to foo".into(),
        })
    }
}

#[test]
fn sends_a_failed_check_back_until_it_passes() {
    let mut c = started(vec![edited(), done(3), edited(), done(4)]);
    let mut check = checks(&[false, true]);
    let turn = prompt_verified(&mut c, "go", Some(&mut check), 3).unwrap();
    assert_eq!(turn.verified, Some(true));
    let retry = sent(&c, "session/prompt")[1]["params"]["prompt"][0]["text"].to_string();
    assert!(retry.contains("undefined reference to foo"), "{retry}");
}

#[test]
fn gives_up_after_the_retry_limit() {
    let mut c = started(vec![edited(), done(3), done(4)]);
    let mut check = checks(&[false, false]);
    let turn = prompt_verified(&mut c, "go", Some(&mut check), 1).unwrap();
    assert_eq!(turn.verified, Some(false));
}

#[test]
fn does_not_check_a_turn_that_changed_nothing() {
    let mut c = started(vec![done(3)]);
    let mut check = checks(&[]);
    let turn = prompt_verified(&mut c, "go", Some(&mut check), 3).unwrap();
    assert_eq!(turn.verified, None);
}

#[test]
fn a_replayed_session_shows_only_what_the_user_typed() {
    let said = |text: &str| {
        update(json!({"sessionUpdate": "user_message_chunk",
                      "content": {"type": "text", "text": text}}))
    };
    let mut c = started(vec![
        said("<session_context>\ninternal\n</session_context>"),
        said("GUIDEfirst question"),
        said("[Function Response: write_file]"),
        reply(3, json!({})),
    ]);
    c.preamble = Some("GUIDE".into());
    c.resume("abc").unwrap();
    assert_eq!(c.ui.user, "first question");
}

#[test]
fn a_file_is_listed_once_in_an_approval() {
    let call = json!({"toolCallId": "t", "kind": "edit", "title": "w",
        "content": [{"type": "diff", "path": "a.c", "oldText": "", "newText": "x"}],
        "locations": [{"path": "a.c"}]});
    let mut c = started(vec![permission(call), done(3)]);
    c.prompt("go").unwrap();
    assert_eq!(c.ui.asked[0].paths, [PathBuf::from("a.c")]);
}

#[test]
fn tells_the_model_why_the_policy_blocked_a_call() {
    let call = json!({"toolCallId": "t", "kind": "execute", "title": "git push --force"});
    let mut c = started(vec![permission(call), done(3), done(4), done(5)]);
    c.prompt("go").unwrap();
    c.prompt("next").unwrap();
    c.prompt("after").unwrap();
    let prompts = sent(&c, "session/prompt");
    let note = prompts[1]["params"]["prompt"][0]["text"].as_str().unwrap();
    assert!(
        note.contains("git push --force") && note.contains("remote history"),
        "{note}"
    );
    assert_eq!(prompts[1]["params"]["prompt"][1]["text"], "next");
    assert_eq!(prompts[2]["params"]["prompt"].as_array().unwrap().len(), 1);
}

#[test]
fn a_replay_hides_the_note_about_blocked_calls() {
    let mut c = started(vec![
        update(
            json!({"sessionUpdate": "user_message_chunk", "content": {"type": "text",
            "text": "[gemini-rs note]\nblocked\n[end of note]\nnext"}}),
        ),
        reply(3, json!({})),
    ]);
    c.resume("abc").unwrap();
    assert_eq!(c.ui.user, "next");
}
