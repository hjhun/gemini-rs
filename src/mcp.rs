//! A small MCP server over stdio. It gives the model one tool, `delegate`, so
//! that it can have other sessions investigate for it.
use serde_json::{Value, json};
use std::io::{self, BufRead, Write};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::channel;
use std::thread;

pub const TOOL: &str = "delegate";
/// Most subagents one call may start.
pub const MAX_TASKS: usize = 4;

fn tools() -> Value {
    json!([{
        "name": TOOL,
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
    }])
}

fn text(text: String, is_error: bool) -> Value {
    json!({"content": [{"type": "text", "text": text}], "isError": is_error})
}

fn call(params: &Value, work: &impl Fn(&[String]) -> Vec<io::Result<String>>) -> Value {
    if params["name"] != TOOL {
        return text("unknown tool".into(), true);
    }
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
    work: impl Fn(&[String]) -> Vec<io::Result<String>>,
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
            Some("tools/list") => Ok(json!({"tools": tools()})),
            Some("tools/call") => {
                interrupts.store(0, Ordering::SeqCst);
                Ok(call(params, &work))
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
