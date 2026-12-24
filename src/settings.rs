//! gemini-cli's settings file, which gemini-rs adds to and never rewrites
//! carelessly.
use serde_json::{Map, Value};
use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

/// The files backed up by this run: a second change must not replace the copy of
/// how they were before the first.
static BACKED_UP: Mutex<Option<HashSet<PathBuf>>> = Mutex::new(None);

pub fn settings_file(home: &Path) -> PathBuf {
    home.join(".gemini/settings.json")
}

/// The settings, `{}` without a file. `None` if it is not plain JSON, such as
/// one with comments: rewriting it would lose them.
pub fn read(home: &Path) -> io::Result<Option<Map<String, Value>>> {
    match fs::read_to_string(settings_file(home)) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Some(Map::new())),
        Err(e) => Err(e),
        Ok(text) if text.trim().is_empty() => Ok(Some(Map::new())),
        Ok(text) => Ok(serde_json::from_str(&text).ok()),
    }
}

/// Writes through a neighbour, so that the file is never half written.
pub fn save(home: &Path, settings: Map<String, Value>) -> io::Result<()> {
    let file = settings_file(home);
    // Renaming over a link would replace the link, not what it points at.
    let file = file.canonicalize().unwrap_or(file);
    let mode = fs::metadata(&file).map(|m| m.permissions()).ok();
    if mode.is_some()
        && BACKED_UP
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get_or_insert_default()
            .insert(file.clone())
    {
        fs::copy(&file, file.with_extension("json.gemini-rs.bak"))?;
    }
    let text = serde_json::to_string_pretty(&Value::Object(settings))?;
    let temporary = file.with_extension(format!("json.{}", std::process::id()));
    fs::write(&temporary, text + "\n")?;
    if let Some(mode) = mode {
        fs::set_permissions(&temporary, mode)?;
    }
    fs::rename(temporary, file)
}
