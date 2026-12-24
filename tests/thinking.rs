//! The one setting of gemini-cli's that gemini-rs changes: how hard the model
//! thinks.
use gemini_rs::thinking::{self, Outcome};
use serde_json::{Value, json};
use std::fs;
use std::path::{Path, PathBuf};

/// A home whose settings.json holds `settings`, and a state directory.
fn home(name: &str, settings: Option<&str>) -> (PathBuf, PathBuf) {
    let root = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("thinking-{name}"));
    let _ = fs::remove_dir_all(&root);
    let (home, state) = (root.join("home"), root.join("state"));
    fs::create_dir_all(home.join(".gemini")).unwrap();
    if let Some(text) = settings {
        fs::write(home.join(".gemini/settings.json"), text).unwrap();
    }
    (home, state)
}

fn read(home: &Path) -> String {
    fs::read_to_string(home.join(".gemini/settings.json")).unwrap_or_default()
}

fn levels(home: &Path) -> Vec<String> {
    let settings: Value = serde_json::from_str(&read(home)).unwrap();
    settings["modelConfigs"]["customOverrides"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|o| {
            o["modelConfig"]["generateContentConfig"]["thinkingConfig"]["thinkingLevel"]
                .as_str()
                .map(String::from)
        })
        .collect()
}

#[test]
fn medium_is_added_once_and_the_rest_is_kept() {
    let before = r#"{"zeta": 1, "alpha": {"b": 2}, "model": {"name": "x"}}"#;
    let (home, state) = home("add", Some(before));
    assert_eq!(thinking::first_run(&home, &state).unwrap(), Outcome::Added);
    assert_eq!(levels(&home), ["MEDIUM"]);
    let text = read(&home);
    assert!(text.find("zeta") < text.find("alpha"), "order kept: {text}");
    let settings: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(settings["alpha"], json!({"b": 2}));
    let backup = home.join(".gemini/settings.json.gemini-rs.bak");
    assert_eq!(fs::read_to_string(backup).unwrap(), before);
    // Once: what the user takes out again stays out.
    fs::write(home.join(".gemini/settings.json"), before).unwrap();
    assert_eq!(
        thinking::first_run(&home, &state).unwrap(),
        Outcome::Nothing
    );
    assert_eq!(read(&home), before);
}

#[test]
fn a_level_the_user_has_set_is_left_alone() {
    let own = json!({"modelConfigs": {"overrides": [{
        "match": {"model": "gemini-3.8-flash"},
        "modelConfig": {"generateContentConfig": {"thinkingConfig": {"thinkingLevel": "LOW"}}}
    }]}})
    .to_string();
    let (home, state) = home("own", Some(&own));
    assert_eq!(
        thinking::first_run(&home, &state).unwrap(),
        Outcome::Nothing
    );
    assert_eq!(read(&home), own);
    assert!(thinking::set(&home, &state, Some("high")).is_err());
    assert_eq!(read(&home), own);
}

#[test]
fn a_file_with_comments_is_not_rewritten_and_is_told_of_once() {
    let text = "{\n  // mine\n  \"a\": 1\n}\n";
    let (home, state) = home("comments", Some(text));
    let Outcome::Manual(snippet) = thinking::first_run(&home, &state).unwrap() else {
        panic!("rewrote a file it cannot read");
    };
    assert!(snippet.contains("thinkingLevel"), "{snippet}");
    assert_eq!(read(&home), text);
    assert_eq!(
        thinking::first_run(&home, &state).unwrap(),
        Outcome::Nothing
    );
    assert!(thinking::set(&home, &state, Some("low")).is_err());
}

#[test]
fn without_gemini_set_up_nothing_is_created() {
    let (home, state) = home("absent", None);
    fs::remove_dir(home.join(".gemini")).unwrap();
    assert_eq!(
        thinking::first_run(&home, &state).unwrap(),
        Outcome::Nothing
    );
    assert!(!home.join(".gemini").exists());
}

#[test]
fn the_level_can_be_changed_and_ours_removed() {
    let (home, state) = home("set", None);
    assert_eq!(thinking::first_run(&home, &state).unwrap(), Outcome::Added);
    thinking::set(&home, &state, Some("high")).unwrap();
    assert_eq!(levels(&home), ["HIGH"]);
    thinking::set(&home, &state, None).unwrap();
    assert!(levels(&home).is_empty());
    let settings: Value = serde_json::from_str(&read(&home)).unwrap();
    assert_eq!(settings, json!({}), "nothing of ours left");
    assert_eq!(
        thinking::first_run(&home, &state).unwrap(),
        Outcome::Nothing
    );
    assert!(thinking::set(&home, &state, Some("max")).is_err());
}

#[test]
fn the_level_in_force_is_the_workspaces_then_the_users_then_high() {
    let (home, state) = home("level", None);
    let workspace = home.join("ws");
    assert_eq!(thinking::level(&home, &workspace), "High");
    thinking::first_run(&home, &state).unwrap();
    assert_eq!(thinking::level(&home, &workspace), "Medium");
    fs::create_dir_all(workspace.join(".gemini")).unwrap();
    let own = json!({"modelConfigs": {"overrides": [{
        "match": {"model": "gemini-3.8-flash"},
        "modelConfig": {"generateContentConfig": {"thinkingConfig": {"thinkingLevel": "LOW"}}}
    }]}});
    fs::write(workspace.join(".gemini/settings.json"), own.to_string()).unwrap();
    assert_eq!(thinking::level(&home, &workspace), "Low");
}

#[test]
fn a_model_named_in_the_settings_counts_as_chosen() {
    let (home, _) = home(
        "chosen",
        Some(r#"{"model": {"compressionThreshold": 0.5}}"#),
    );
    assert!(!thinking::model_chosen(&home, &home.join("ws")));
    fs::write(
        home.join(".gemini/settings.json"),
        r#"{"model": {"name": "gemini-2.5-pro"}}"#,
    )
    .unwrap();
    assert!(thinking::model_chosen(&home, &home.join("ws")));
}
