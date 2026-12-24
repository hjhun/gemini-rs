//! The record of what was asked and what is left.
use gemini_rs::ledger::{Ledger, only_looks};
use serde_json::json;
use std::path::Path;

#[test]
fn it_is_kept_for_the_session_it_belongs_to() {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("ledger");
    let _ = std::fs::remove_dir_all(&dir);
    let mut ledger = Ledger::default();
    ledger.open(&dir, "abc-1");
    ledger.asked("first request");
    let plan = json!({"steps": [{"text": "step one", "status": "todo"}]});
    ledger.plan(&plan).unwrap();
    let mut again = Ledger::default();
    again.open(&dir, "abc-1");
    assert!(again.reminder().unwrap().contains("first request"));
    again.open(&dir, "other");
    assert!(again.reminder().is_none());
    // A session id is never a path.
    again.open(&dir, "../../x");
    again.asked("y");
    assert!(!dir.join("../../x.json").exists());
}

#[test]
fn only_the_first_and_latest_requests_are_repeated_and_cut_short() {
    let mut ledger = Ledger::default();
    for n in 0..20 {
        ledger.asked(&format!("request number {n} {}", "가".repeat(2000)));
    }
    let reminder = ledger.reminder().unwrap();
    assert!(reminder.contains("number 0 ") && reminder.contains("number 19 "));
    assert!(!reminder.contains("number 5 "));
    assert!(
        reminder.chars().count() < 4000,
        "{}",
        reminder.chars().count()
    );
}

#[test]
fn a_malformed_plan_changes_nothing() {
    let mut ledger = Ledger::default();
    ledger
        .plan(&json!({"steps": [{"text": "keep", "status": "todo"}]}))
        .unwrap();
    for bad in [
        json!({}),
        json!({"steps": [{"text": "x", "status": "maybe"}]}),
        json!({"requirements": "one"}),
    ] {
        assert!(ledger.plan(&bad).is_err(), "{bad}");
    }
    assert!(ledger.open_items().unwrap().contains("keep"));
}

#[test]
fn looking_is_not_checking() {
    for command in ["cat a.rs", "grep -n x a.rs", "git diff", "ls -la", "rg foo"] {
        assert!(only_looks(command), "{command}");
    }
    for command in [
        "cargo test",
        "make",
        "./run.sh",
        "cat a && make",
        "gcc -c a.c",
    ] {
        assert!(!only_looks(command), "{command}");
    }
}
