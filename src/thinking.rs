//! How hard the model thinks. gemini-cli runs gemini-3.8-flash at HIGH and takes
//! another level only from the user's settings.json, so that is where ours goes.
//! It is the one setting of gemini-cli's that gemini-rs changes.
use crate::settings::{self, save, settings_file};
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

/// How hard `MODEL` thinks in `workspace`, as gemini-cli would have it: what the
/// workspace's settings say, then the user's, and HIGH without either.
pub fn level(home: &Path, workspace: &Path) -> String {
    let said = |root: &Path| {
        let settings = settings::read(root).ok().flatten()?;
        let configs = settings.get("modelConfigs")?;
        let level = |config: &Value| {
            let level = &config["generateContentConfig"]["thinkingConfig"]["thinkingLevel"];
            level.as_str().map(String::from)
        };
        ["customOverrides", "overrides"]
            .iter()
            .flat_map(|key| configs[key].as_array().into_iter().flatten().rev())
            .filter(|o| o["match"]["model"] == MODEL)
            .find_map(|o| level(&o["modelConfig"]))
            .or_else(|| {
                ["customAliases", "aliases"]
                    .iter()
                    .find_map(|key| level(&configs[key][MODEL]["modelConfig"]))
            })
    };
    let level = said(workspace)
        .or_else(|| said(home))
        .unwrap_or_else(|| "high".into());
    let mut letters = level.chars();
    letters.next().map_or(String::new(), |first| {
        first.to_uppercase().collect::<String>() + &letters.as_str().to_lowercase()
    })
}

/// Whether the settings of `home` or `workspace` already choose a model.
pub fn model_chosen(home: &Path, workspace: &Path) -> bool {
    [home, workspace].iter().any(|root| {
        let settings = settings::read(root).ok().flatten();
        settings.is_some_and(|s| s.get("model").is_some_and(|m| m["name"].is_string()))
    })
}

/// Sets MEDIUM the first time gemini-rs runs where gemini-cli has been set up,
/// unless the user has said otherwise. Never again after that.
pub fn first_run(home: &Path, state: &Path) -> io::Result<Outcome> {
    if record(state).is_some() || !home.join(".gemini").is_dir() {
        return Ok(Outcome::Nothing);
    }
    let Some(mut settings) = settings::read(home)? else {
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
    let Some(mut settings) = settings::read(home)? else {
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
