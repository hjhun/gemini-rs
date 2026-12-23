//! A small MCP server over stdio. It gives the model `delegate`, to have other
//! sessions investigate for it, and `check`, to run the user's verification.
use crate::verify::Check;
use serde_json::{Value, json};
use std::io::{self, BufRead, Write};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::channel;
use std::thread;

pub const DELEGATE: &str = "delegate";
pub const CHECK: &str = "check";
/// Most subagents one call may start.
pub const MAX_TASKS: usize = 4;

fn check_tool() -> Value {
    json!({
        "name": CHECK,
        "description": "Run the user's verification command (build or tests) in \
            the workspace and return whether it passed and the end of its output. \
            Call it after changing code, and after a fix, rather than guessing \
            the command or assuming the change works.",
        "inputSchema": {"type": "object", "properties": {}}
    })
}

fn delegate_tool() -> Value {
    json!({
        "name": DELEGATE,
        "description": "Hand independent investigations to subagents that run in \
            parallel, each with a fresh context. They can read and search the \
            workspace but not change it, and they return only their findings. Use \
            it to explore several areas at once, or to have a change reviewed by \
            someone who did not write it. A subagent sees nothing of this \
            conversation, so each task must say everything it needs.",
        "inputSchema": {
            "type": "object",
            "properties": {"tasks": {
                "type": "array",
                "items": {"type": "string"},
                "minItems": 1,
                "maxItems": MAX_TASKS,
                "description": "One complete instruction per subagent"
            }},
            "required": ["tasks"]
        },
        "annotations": {"readOnlyHint": true}
    })
}

fn text(text: String, is_error: bool) -> Value {
    json!({"content": [{"type": "text", "text": text}], "isError": is_error})
}

/// Runs one subagent per task.
pub type Delegate<'a> = dyn Fn(&[String]) -> Vec<io::Result<String>> + 'a;

/// What the server can do.
pub struct Tools<'a> {
    /// `None` when subagents are turned off.
    pub delegate: Option<&'a Delegate<'a>>,
    /// Runs the user's check; `Ok(None)` when none is set.
    pub check: &'a dyn Fn() -> io::Result<Option<Check>>,
}

fn call(params: &Value, offered: &Tools) -> Value {
    if params["name"] == CHECK {
        return match (offered.check)() {
            Ok(Some(check)) => {
                let verdict = if check.ok { "passed" } else { "FAILED" };
                text(format!("{verdict}\n\n{}", check.output), false)
            }
            Ok(None) => text("the user has set no check command".into(), true),
            Err(e) => text(format!("the check could not run: {e}"), true),
        };
    }
    let Some(work) = offered.delegate.filter(|_| params["name"] == DELEGATE) else {
        return text("unknown tool".into(), true);
    };
    let tasks: Option<Vec<String>> = params["arguments"]["tasks"]
        .as_array()
        .filter(|t| (1..=MAX_TASKS).contains(&t.len()))
        .and_then(|t| t.iter().map(|v| v.as_str().map(String::from)).collect());
    let Some(tasks) = tasks else {
        return text(format!("tasks must be 1 to {MAX_TASKS} strings"), true);
    };
    let reports: Vec<String> = work(&tasks)
        .into_iter()
        .zip(1..)
        .map(|(result, number)| match result {
            Ok(answer) => format!("## Subagent {number}\n\n{answer}"),
            Err(e) => format!("## Subagent {number} failed\n\n{e}"),
        })
        .collect();
    text(reports.join("\n\n"), false)
}

/// Serves until the input ends. A cancelled or closed connection counts as
/// Ctrl-C for the work in progress.
pub fn serve(
    input: impl BufRead + Send + 'static,
    mut output: impl Write,
    interrupts: &'static AtomicUsize,
    offered: &Tools,
) -> io::Result<()> {
    let (sender, requests) = channel();
    thread::spawn(move || {
        for line in input.lines() {
            let Ok(line) = line else { break };
            let Ok(message) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            if message["method"] == "notifications/cancelled" {
                interrupts.fetch_add(1, Ordering::SeqCst);
            } else if sender.send(message).is_err() {
                break;
            }
        }
    });
    for request in requests {
        if request["id"].is_null() {
            continue;
        }
        let params = &request["params"];
        let result = match request["method"].as_str() {
            Some("initialize") => Ok(json!({
                "protocolVersion": params["protocolVersion"],
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "gemini-rs", "version": env!("CARGO_PKG_VERSION")},
            })),
            Some("tools/list") => {
                let delegate = offered.delegate.map(|_| delegate_tool());
                let tools: Vec<Value> = delegate.into_iter().chain([check_tool()]).collect();
                Ok(json!({"tools": tools}))
            }
            Some("tools/call") => {
                interrupts.store(0, Ordering::SeqCst);
                Ok(call(params, offered))
            }
            Some("ping") => Ok(json!({})),
            _ => Err(json!({"code": -32601, "message": "method not found"})),
        };
        let mut reply = json!({"jsonrpc": "2.0", "id": request["id"]});
        match result {
            Ok(result) => reply["result"] = result,
            Err(error) => reply["error"] = error,
        }
        writeln!(output, "{reply}")?;
        output.flush()?;
    }
    Ok(())
}
