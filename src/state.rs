use serde_json::{Map, Value};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

/// Where gemini-rs keeps its own data.
pub fn dir() -> PathBuf {
    let base = std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| {
            PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".local/state")
        });
    base.join("gemini-rs")
}

fn read(dir: &Path) -> Map<String, Value> {
    fs::read(dir.join("sessions.json"))
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

pub fn save_session(dir: &Path, workspace: &Path, id: &str) -> io::Result<()> {
    let mut sessions = read(dir);
    sessions.insert(workspace.display().to_string(), id.into());
    fs::create_dir_all(dir)?;
    let temporary = dir.join(format!("sessions.json.{}", std::process::id()));
    fs::write(&temporary, Value::Object(sessions).to_string())?;
    fs::rename(temporary, dir.join("sessions.json"))
}

pub fn last_session(dir: &Path, workspace: &Path) -> Option<String> {
    let id = read(dir).remove(&workspace.display().to_string())?;
    id.as_str().map(String::from)
}
