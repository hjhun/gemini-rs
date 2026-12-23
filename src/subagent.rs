//! A separate read-only session that answers one question.
use crate::client::{Client, Ui};
use crate::policy::ToolRequest;
use crate::process::AgentProcess;
use crate::rules;
use std::io;
use std::path::Path;
use std::sync::atomic::AtomicUsize;

/// Most of one answer that goes back to the model that asked.
const LIMIT: usize = 20_000;

/// Collects the answer and refuses everything that needs approval.
#[derive(Default)]
struct Silent(String);

impl Ui for Silent {
    fn agent_text(&mut self, text: &str) {
        self.0.push_str(text);
    }
    fn notice(&mut self, _text: &str) {}
    fn approve(&mut self, _request: &ToolRequest) -> bool {
        false
    }
}

pub fn ask(
    agent: &str,
    workspace: &Path,
    model: Option<&str>,
    task: &str,
    interrupts: &'static AtomicUsize,
) -> io::Result<String> {
    let process = AgentProcess::spawn(agent, workspace, false)?;
    let mut client = Client::new(process, Silent::default(), workspace.to_path_buf());
    client.interrupts = interrupts;
    client.preamble = rules::guidance(workspace, &rules::home());
    client.start()?;
    client.set_mode("plan")?;
    if let Some(model) = model {
        client.set_model(model)?;
    }
    let stop = client.prompt(&format!(
        "You are a subagent. Investigate only; change nothing. Answer with your \
         findings, citing files and lines, and nothing else.\n\n{task}"
    ))?;
    let mut answer = client.ui.0;
    if let Some((end, _)) = answer.char_indices().nth(LIMIT) {
        answer.truncate(end);
        answer.push_str("\n(answer cut off)");
    }
    if stop != "end_turn" {
        answer.push_str(&format!("\n(stopped early: {stop})"));
    }
    Ok(answer)
}
