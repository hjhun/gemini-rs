//! How hard the model thinks. gemini-cli runs gemini-3.8-flash at HIGH and takes
//! another level only from the user's settings.json, so that is where ours goes.
//! It is the one setting of gemini-cli's that gemini-rs changes.
use serde_json::{Map, Value, json};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

pub const MODEL: &str = "gemini-3.8-flash";
/// Levels the model accepts; it refuses `minimal`.
const LEVELS: [&str; 3] = ["low", "medium", "high"];

#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    Nothing,
    Added,
    /// The file cannot be rewritten; this is what the user may put in it.
    Manual(String),
}

fn settings_file(home: &Path) -> PathBuf {
    home.join(".gemini/settings.json")
}

fn record_file(state: &Path) -> PathBuf {
    state.join("thinking.json")
}

/// The entry of `modelConfigs.customOverrides` that sets the level.
fn entry(level: &str) -> Value {
    json!({
        "match": {"model": MODEL},
        "modelConfig": {"generateContentConfig": {"thinkingConfig": {
            "thinkingLevel": level.to_uppercase()
        }}}
    })
}

fn snippet(level: &str) -> String {
    let settings = json!({"modelConfigs": {"customOverrides": [entry(level)]}});
    serde_json::to_string_pretty(&settings).unwrap_or_default()
}

/// The settings, `{}` without a file. `None` if it is not plain JSON, such as
/// one with comments: rewriting it would lose them.
fn settings(home: &Path) -> io::Result<Option<Map<String, Value>>> {
    match fs::read_to_string(settings_file(home)) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Some(Map::new())),
        Err(e) => Err(e),
        Ok(text) if text.trim().is_empty() => Ok(Some(Map::new())),
        Ok(text) => Ok(serde_json::from_str(&text).ok()),
    }
}

/// What we added earlier, and whether the first run is behind us.
fn record(state: &Path) -> Option<Value> {
    serde_json::from_slice(&fs::read(record_file(state)).ok()?).ok()
}

fn remember(state: &Path, added: &Value) -> io::Result<()> {
    fs::create_dir_all(state)?;
    fs::write(record_file(state), json!({"added": added}).to_string())
}

/// Whether something other than `ours` already says how the model thinks.
fn set_by_user(settings: &Map<String, Value>, ours: &Value) -> bool {
    let Some(configs) = settings.get("modelConfigs") else {
        return false;
    };
    let thinks = |v: &Value| v.to_string().contains("\"thinking");
    let overridden = ["overrides", "customOverrides"].iter().any(|key| {
        configs[key]
            .as_array()
            .into_iter()
            .flatten()
            .any(|o| o != ours && o["match"]["model"] == MODEL && thinks(o))
    });
    overridden
        || ["aliases", "customAliases"]
            .iter()
            .any(|key| thinks(&configs[key][MODEL]))
}

/// Writes through a neighbour, so that the file is never half written.
fn save(home: &Path, settings: Map<String, Value>) -> io::Result<()> {
    let file = settings_file(home);
    // Renaming over a link would replace the link, not what it points at.
    let file = file.canonicalize().unwrap_or(file);
    let mode = fs::metadata(&file).map(|m| m.permissions()).ok();
    if mode.is_some() {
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

/// Takes `ours` out, with whatever is left empty by that.
fn remove(settings: &mut Map<String, Value>, ours: &Value) {
    let Some(configs) = settings
        .get_mut("modelConfigs")
        .and_then(Value::as_object_mut)
    else {
        return;
    };
    let Some(list) = configs
        .get_mut("customOverrides")
        .and_then(Value::as_array_mut)
    else {
        return;
    };
    list.retain(|o| o != ours);
    if list.is_empty() {
        configs.shift_remove("customOverrides");
    }
    if configs.is_empty() {
        settings.shift_remove("modelConfigs");
    }
}

fn add(settings: &mut Map<String, Value>, new: Value) -> io::Result<()> {
    let odd = || io::Error::other("modelConfigs in settings.json is not what gemini-cli reads");
    let configs = settings
        .entry("modelConfigs")
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .ok_or_else(odd)?;
    configs
        .entry("customOverrides")
        .or_insert_with(|| json!([]))
        .as_array_mut()
        .ok_or_else(odd)?
        .push(new);
    Ok(())
}

/// Sets MEDIUM the first time gemini-rs runs where gemini-cli has been set up,
/// unless the user has said otherwise. Never again after that.
pub fn first_run(home: &Path, state: &Path) -> io::Result<Outcome> {
    if record(state).is_some() || !home.join(".gemini").is_dir() {
        return Ok(Outcome::Nothing);
    }
    let Some(mut settings) = settings(home)? else {
        remember(state, &Value::Null)?;
        return Ok(Outcome::Manual(snippet("medium")));
    };
    if set_by_user(&settings, &Value::Null) {
        remember(state, &Value::Null)?;
        return Ok(Outcome::Nothing);
    }
    let new = entry("medium");
    add(&mut settings, new.clone())?;
    save(home, settings)?;
    remember(state, &new)?;
    Ok(Outcome::Added)
}

/// `--thinking`: our setting changed to `level`, or taken out with `None`.
pub fn set(home: &Path, state: &Path, level: Option<&str>) -> io::Result<()> {
    if let Some(level) = level
        && !LEVELS.contains(&level)
    {
        return Err(io::Error::other(
            "--thinking takes low, medium, high or default",
        ));
    }
    let ours = record(state).map_or(Value::Null, |r| r["added"].clone());
    let Some(mut settings) = settings(home)? else {
        return Err(io::Error::other(format!(
            "{} cannot be rewritten without losing its comments; edit it:\n{}",
            settings_file(home).display(),
            snippet(level.unwrap_or("medium"))
        )));
    };
    if level.is_some() && set_by_user(&settings, &ours) {
        return Err(io::Error::other(format!(
            "{} already says how {MODEL} thinks; change it there",
            settings_file(home).display()
        )));
    }
    let before = settings.clone();
    remove(&mut settings, &ours);
    let new = level.map_or(Value::Null, entry);
    if level.is_some() {
        fs::create_dir_all(home.join(".gemini"))?;
        add(&mut settings, new.clone())?;
    }
    if settings != before {
        save(home, settings)?;
    }
    remember(state, &new)
}
