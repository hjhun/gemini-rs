#![cfg(unix)]
//! A second, fresh session looks at what is not committed.
use gemini_rs::client::{Client, Transport, Ui};
use gemini_rs::policy::ToolRequest;
use serde_json::{Value, json};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::Duration;

struct Unused;

impl Transport for Unused {
    fn send(&mut self, _: &Value) -> io::Result<()> {
        Ok(())
    }
    fn recv(&mut self, _: Option<Duration>) -> io::Result<Value> {
        Err(io::ErrorKind::UnexpectedEof.into())
    }
}

struct Silent;

impl Ui for Silent {
    fn agent_text(&mut self, _: &str) {}
    fn notice(&mut self, _: &str) {}
    fn approve(&mut self, _: &ToolRequest) -> bool {
        false
    }
}

fn git(dir: &Path, args: &[&str]) {
    let status = Command::new("git")
        .args(["-c", "user.name=t", "-c", "user.email=t@t"])
        .args(args)
        .current_dir(dir)
        .status()
        .unwrap();
    assert!(status.success(), "{args:?}");
}

fn repository(name: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("review-{name}"));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("a.c"), "int a;\n").unwrap();
    fs::write(dir.join(".env"), "TOKEN=old\n").unwrap();
    git(&dir, &["init", "-q"]);
    git(&dir, &["add", "-A"]);
    git(&dir, &["commit", "-qm", "one"]);
    dir.canonicalize().unwrap()
}

type Tasks = Arc<Mutex<Vec<String>>>;

fn client(workspace: &Path) -> (Client<Unused, Silent>, Tasks) {
    let tasks = Tasks::default();
    let seen = Arc::clone(&tasks);
    let mut c = Client::new(Unused, Silent, workspace.to_path_buf());
    c.delegate = Some(Box::new(move |given: &[String]| {
        seen.lock().unwrap().extend_from_slice(given);
        vec![Ok("a.c:1 is wrong".to_string())]
    }));
    (c, tasks)
}

#[test]
fn the_uncommitted_change_goes_to_a_reviewer_without_the_secrets() {
    let dir = repository("change");
    fs::write(dir.join("a.c"), "int broken;\n").unwrap();
    fs::write(dir.join(".env"), "TOKEN=hunter2\n").unwrap();
    let (mut c, tasks) = client(&dir);
    let (report, failed) = c.call_tool("review", &json!({"focus": "overflow"}));
    assert!(!failed, "{report}");
    assert!(report.contains("a.c:1 is wrong"), "{report}");
    assert!(report.contains(".env"), "says what was left out: {report}");
    let tasks = tasks.lock().unwrap();
    assert_eq!(tasks.len(), 1);
    assert!(
        tasks[0].contains("+int broken;") && tasks[0].contains("overflow"),
        "{}",
        tasks[0]
    );
    assert!(!tasks[0].contains("hunter2"), "{}", tasks[0]);
}

#[test]
fn nothing_to_review_starts_no_reviewer() {
    let (mut c, tasks) = client(&repository("clean"));
    let (report, failed) = c.call_tool("review", &json!({}));
    assert!(!failed && report.contains("nothing"), "{report}");
    assert!(tasks.lock().unwrap().is_empty());
}

#[test]
fn a_very_long_change_is_cut_and_says_so() {
    let dir = repository("long");
    fs::write(dir.join("a.c"), "int x;\n".repeat(20_000)).unwrap();
    let (mut c, tasks) = client(&dir);
    let (report, _) = c.call_tool("review", &json!({}));
    assert!(report.contains("cut"), "{report}");
    assert!(tasks.lock().unwrap()[0].chars().count() < 62_000);
}

#[test]
fn without_subagents_there_is_no_review() {
    let dir = repository("none");
    let mut c = Client::new(Unused, Silent, dir);
    let (report, failed) = c.call_tool("review", &json!({}));
    assert!(failed && report.contains("subagents"), "{report}");
}
