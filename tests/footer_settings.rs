//! Which items gemini-cli's footer shows, set once so that there is something to
//! draw the bars from.
use gemini_rs::statusline;
use gemini_rs::thinking::{self, Outcome};
use serde_json::{Value, json};
use std::fs;
use std::path::{Path, PathBuf};

fn home(name: &str, settings: Option<&str>) -> (PathBuf, PathBuf) {
    let root = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("footer-{name}"));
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

#[test]
fn the_items_are_added_once_and_the_rest_is_kept() {
    let before = r#"{"ui": {"theme": "x"}, "model": {"name": "y"}}"#;
    let (home, state) = home("add", Some(before));
    assert_eq!(
        statusline::first_run(&home, &state).unwrap(),
        Outcome::Added
    );
    let settings: Value = serde_json::from_str(&read(&home)).unwrap();
    assert_eq!(
        settings["ui"],
        json!({"theme": "x", "footer": {"items": [
            "model-name", "context-used", "quota", "workspace", "git-branch", "sandbox"
        ]}})
    );
    assert_eq!(settings["model"], json!({"name": "y"}));
    // Once: what the user takes out again stays out.
    fs::write(home.join(".gemini/settings.json"), before).unwrap();
    assert_eq!(
        statusline::first_run(&home, &state).unwrap(),
        Outcome::Nothing
    );
    assert_eq!(read(&home), before);
}

#[test]
fn a_footer_the_user_has_set_up_is_left_alone() {
    let before = r#"{"ui": {"footer": {"hideCWD": true}}}"#;
    let (home, state) = home("own", Some(before));
    assert_eq!(
        statusline::first_run(&home, &state).unwrap(),
        Outcome::Nothing
    );
    assert_eq!(read(&home), before);
}

#[test]
fn a_file_with_comments_is_not_rewritten() {
    let before = "{\n  // mine\n}\n";
    let (home, state) = home("comments", Some(before));
    let Outcome::Manual(snippet) = statusline::first_run(&home, &state).unwrap() else {
        panic!("rewrote a file it cannot read");
    };
    assert!(snippet.contains("context-used"), "{snippet}");
    assert_eq!(read(&home), before);
}

#[test]
fn without_gemini_set_up_nothing_is_created() {
    let (home, state) = home("absent", None);
    fs::remove_dir(home.join(".gemini")).unwrap();
    assert_eq!(
        statusline::first_run(&home, &state).unwrap(),
        Outcome::Nothing
    );
    assert!(!home.join(".gemini").exists());
}

#[test]
fn the_backup_keeps_the_file_as_it_was_before_both_changes() {
    let before = r#"{"a": 1}"#;
    let (home, state) = home("both", Some(before));
    assert_eq!(thinking::first_run(&home, &state).unwrap(), Outcome::Added);
    assert_eq!(
        statusline::first_run(&home, &state).unwrap(),
        Outcome::Added
    );
    let backup = home.join(".gemini/settings.json.gemini-rs.bak");
    assert_eq!(fs::read_to_string(backup).unwrap(), before);
}
