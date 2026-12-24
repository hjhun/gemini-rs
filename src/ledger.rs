//! What the user asked for and what is left of it, kept outside the model's
//! context, which a long session summarises.
use serde_json::{Value, json};
use std::fs;
use std::path::{Path, PathBuf};

/// Most of one request or entry that is kept.
const ENTRY: usize = 500;
/// Requests repeated after the first one.
const LATEST: usize = 3;
/// Most requirements or steps.
const ENTRIES: usize = 30;

const STATUSES: [&str; 3] = ["todo", "doing", "done"];

/// Commands that show things and neither build nor test them.
const LOOKS: [&str; 16] = [
    "cat", "grep", "rg", "head", "tail", "wc", "find", "ls", "pwd", "echo", "sed", "stat", "file",
    "which", "tree", "git",
];

/// Whether a command only looks, so that running it has checked nothing.
pub fn only_looks(command: &str) -> bool {
    !command.contains([';', '&', '|'])
        && command
            .split_whitespace()
            .next()
            .is_some_and(|first| LOOKS.contains(&first))
}

fn short(text: &str) -> String {
    let mut short: String = text.trim().chars().take(ENTRY).collect();
    if short.len() < text.trim().len() {
        short.push('…');
    }
    short
}

#[derive(Default)]
pub struct Ledger {
    requests: Vec<String>,
    requirements: Vec<String>,
    /// What to do, and how far it is.
    steps: Vec<(String, String)>,
    file: Option<PathBuf>,
    session: String,
}

fn strings(value: &Value) -> Vec<String> {
    let all = value.as_array().into_iter().flatten();
    all.filter_map(Value::as_str).map(String::from).collect()
}

impl Ledger {
    /// Turns to the record of `session` under `dir`, if it is not open already.
    pub fn open(&mut self, dir: &Path, session: &str) {
        if self.session == session {
            return;
        }
        // The id comes from gemini-cli and must not become a path.
        let safe = !session.is_empty()
            && session
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
        let file = safe.then(|| dir.join("ledger").join(format!("{session}.json")));
        let kept: Value = file
            .as_ref()
            .and_then(|file| fs::read(file).ok())
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default();
        *self = Self {
            requests: strings(&kept["requests"]),
            requirements: strings(&kept["requirements"]),
            steps: kept["steps"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|s| Some((s["text"].as_str()?.into(), s["status"].as_str()?.into())))
                .collect(),
            file,
            session: session.into(),
        };
    }

    fn save(&self) {
        let Some(file) = &self.file else { return };
        let steps: Vec<Value> = self
            .steps
            .iter()
            .map(|(text, status)| json!({"text": text, "status": status}))
            .collect();
        let all = json!({"requests": self.requests, "requirements": self.requirements,
                         "steps": steps});
        // Losing the record loses only the reminder.
        let _ = file
            .parent()
            .map_or(Ok(()), fs::create_dir_all)
            .and_then(|()| fs::write(file, all.to_string()));
    }

    /// Keeps the first request and the latest ones.
    pub fn asked(&mut self, request: &str) {
        self.requests.push(short(request));
        if self.requests.len() > LATEST + 1 {
            self.requests.remove(1);
        }
        self.save();
    }

    /// The `plan` tool: replaces the lists it is given.
    pub fn plan(&mut self, args: &Value) -> Result<String, String> {
        let list = |name: &str| match &args[name] {
            Value::Null => Ok(None),
            Value::Array(entries) if entries.len() <= ENTRIES => Ok(Some(entries)),
            _ => Err(format!("{name} must be a list of at most {ENTRIES}")),
        };
        let requirements = list("requirements")?
            .map(|entries| {
                entries
                    .iter()
                    .map(|e| e.as_str().map(short))
                    .collect::<Option<Vec<_>>>()
                    .ok_or("requirements must be strings")
            })
            .transpose()?;
        let steps = list("steps")?
            .map(|entries| {
                entries
                    .iter()
                    .map(|e| {
                        let status = e["status"].as_str().filter(|s| STATUSES.contains(s))?;
                        Some((short(e["text"].as_str()?), status.to_string()))
                    })
                    .collect::<Option<Vec<_>>>()
                    .ok_or("each step needs a text and a status of todo, doing or done")
            })
            .transpose()?;
        if requirements.is_none() && steps.is_none() {
            return Err("give requirements, steps or both".into());
        }
        self.requirements = requirements.unwrap_or_else(|| std::mem::take(&mut self.requirements));
        self.steps = steps.unwrap_or_else(|| std::mem::take(&mut self.steps));
        self.save();
        Ok(self.open_items().unwrap_or_else(|| "all steps done".into()))
    }

    /// The requirements and the steps not done, while there are any of these.
    pub fn open_items(&self) -> Option<String> {
        let open: Vec<String> = self
            .steps
            .iter()
            .filter(|(_, status)| status != "done")
            .map(|(text, status)| format!("- [{status}] {text}\n"))
            .collect();
        if open.is_empty() {
            return None;
        }
        let mut text = String::new();
        if !self.requirements.is_empty() {
            text += "Requirements:\n";
            for requirement in &self.requirements {
                text += &format!("- {requirement}\n");
            }
        }
        text += "Not done yet:\n";
        text += &open.concat();
        Some(text)
    }

    /// Everything worth saying again in the middle of long work.
    pub fn reminder(&self) -> Option<String> {
        let mut text = String::new();
        if !self.requests.is_empty() {
            text += "What the user asked:\n";
            for request in &self.requests {
                text += &format!("- {request}\n");
            }
        }
        text += &self.open_items().unwrap_or_default();
        (!text.is_empty()).then_some(text)
    }
}
