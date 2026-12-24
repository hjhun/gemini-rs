#![cfg(unix)]
//! Regressions for defects found in review.
use gemini_rs::client::{Client, Transport, Ui};
use gemini_rs::parallel::{Parallel, run};
use gemini_rs::policy::{Decision, ToolRequest, evaluate};
use gemini_rs::{snapshot, verify};
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::AtomicUsize;
use std::time::{Duration, Instant};

const RECORDER: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/recording-agent.sh");

/// Outside this crate's own repository, so that git cannot fall back to it.
fn dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("gemini-rs-{}-{name}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn git(dir: &Path, args: &[&str]) {
    let status = Command::new("git")
        .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
        .args(args)
        .current_dir(dir)
        .status()
        .unwrap();
    assert!(status.success(), "{args:?}");
}

fn committed(name: &str) -> PathBuf {
    let repo = dir(name).join("repo");
    fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q"]);
    fs::write(repo.join("a.txt"), "a\n").unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-qm", "init"]);
    repo
}

#[test]
fn undo_never_deletes_a_file_that_was_ignored_before_the_turn() {
    let root = committed("ignored");
    fs::write(root.join(".gitignore"), "secret.txt\ncache/\n").unwrap();
    fs::write(root.join("secret.txt"), "precious").unwrap();
    fs::create_dir(root.join("cache")).unwrap();
    fs::write(root.join("cache/data"), "precious").unwrap();
    let before = snapshot::take(&root).unwrap();
    fs::write(root.join(".gitignore"), "").unwrap();
    fs::write(root.join("new.txt"), "agent").unwrap();
    let after = snapshot::take(&root).unwrap();
    snapshot::restore(&root, &before, &after).unwrap();
    assert!(root.join("secret.txt").exists());
    assert!(root.join("cache/data").exists());
    assert!(!root.join("new.txt").exists(), "the agent's own file goes");
}

#[test]
fn a_repository_without_commits_can_be_reviewed() {
    let root = dir("unborn");
    git(&root, &["init", "-q"]);
    fs::write(root.join("a.txt"), "hello\n").unwrap();
    let now = snapshot::take(&root).unwrap();
    let head = snapshot::head(&root).unwrap();
    assert!(
        snapshot::diff(&root, &head, &now)
            .unwrap()
            .contains("+hello")
    );
}

#[test]
fn a_review_is_not_sent_the_protected_files() {
    let root = committed("secrets");
    fs::create_dir(root.join("sub")).unwrap();
    fs::write(root.join("sub/.env.local"), "TOKEN=hunter2\n").unwrap();
    fs::write(root.join(".env"), "PASSWORD=hunter3\n").unwrap();
    fs::write(root.join("code.c"), "int x;\n").unwrap();
    let now = snapshot::take(&root).unwrap();
    let head = snapshot::head(&root).unwrap();
    let (diff, omitted) = snapshot::review_diff(&root, &head, &now).unwrap();
    assert!(diff.contains("int x;"), "{diff}");
    assert!(!diff.contains("hunter"), "{diff}");
    assert_eq!(omitted, [".env", "sub/.env.local"]);
}

fn command(title: &str, detail: &str) -> ToolRequest {
    ToolRequest {
        kind: "execute".into(),
        title: title.into(),
        detail: detail.into(),
        ..ToolRequest::default()
    }
}

#[test]
fn rm_targets_are_resolved_against_the_directory_the_command_runs_in() {
    let workspace = dir("rmdir");
    fs::create_dir(workspace.join("sub")).unwrap();
    let judge = |title, detail| evaluate(&command(title, detail), &workspace);
    assert!(matches!(
        judge("rm -rf build", "[in /etc]"),
        Decision::Deny(_)
    ));
    assert!(matches!(judge("rm -rf ..", "[in sub]"), Decision::Deny(_)));
    assert_eq!(judge("rm -rf ../build", "[in sub] (clean)"), Decision::Ask);
}

#[test]
fn redirections_are_not_taken_for_targets() {
    let workspace = dir("redirect");
    for line in [
        "rm -rf build > /dev/null",
        "rm -rf build 2>/dev/null",
        "rm -rf build &>/tmp/log",
        "rm -rf build >> ../log 2>&1",
    ] {
        assert_eq!(
            evaluate(&command(line, ""), &workspace),
            Decision::Ask,
            "{line}"
        );
    }
    for line in ["rm -rf /etc > log", "echo hi > log; rm -rf /etc"] {
        let decision = evaluate(&command(line, ""), &workspace);
        assert!(matches!(decision, Decision::Deny(_)), "{line}");
    }
}

#[derive(Default)]
struct Script {
    incoming: VecDeque<Value>,
    sent: Vec<Value>,
}

impl Transport for Script {
    fn send(&mut self, message: &Value) -> io::Result<()> {
        self.sent.push(message.clone());
        Ok(())
    }
    fn recv(&mut self, _timeout: Option<Duration>) -> io::Result<Value> {
        self.incoming
            .pop_front()
            .ok_or_else(|| io::ErrorKind::UnexpectedEof.into())
    }
}

#[derive(Default)]
struct Asked(Vec<ToolRequest>);

impl Ui for Asked {
    fn agent_text(&mut self, _: &str) {}
    fn notice(&mut self, _: &str) {}
    fn approve(&mut self, request: &ToolRequest) -> bool {
        self.0.push(request.clone());
        true
    }
}

fn client(incoming: Vec<Value>) -> Client<Script, Asked> {
    let script = Script {
        incoming: incoming.into(),
        sent: vec![],
    };
    Client::new(script, Asked::default(), PathBuf::from("/work"))
}

#[test]
fn an_approval_carries_what_the_agent_says_about_the_command() {
    let call = json!({"kind": "execute", "title": "make", "content": [
        {"type": "content", "content": {"type": "text", "text": "[in sub] (build)"}}]});
    let mut c = client(vec![
        json!({"id": 9, "method": "session/request_permission",
               "params": {"options": [], "toolCall": call}}),
        json!({"id": 1, "result": {"stopReason": "end_turn"}}),
    ]);
    c.prompt("go").unwrap();
    assert_eq!(c.ui.0[0].detail, "[in sub] (build)");
}

#[test]
fn a_failed_prompt_keeps_the_guidance_and_notes_for_the_next_one() {
    let mut c = client(vec![
        json!({"id": 1, "error": {"code": 500, "message": "busy"}}),
        json!({"id": 2, "result": {"stopReason": "end_turn"}}),
    ]);
    c.preamble = Some("GUIDE".into());
    c.notes.push("NOTE".into());
    assert!(c.prompt("go").is_err());
    c.prompt("go").unwrap();
    let blocks = c.transport.sent[1]["params"]["prompt"].to_string();
    assert!(
        blocks.contains("GUIDE") && blocks.contains("NOTE"),
        "{blocks}"
    );
}

#[test]
fn a_check_does_not_wait_for_a_daemon_that_keeps_the_output_open() {
    let started = Instant::now();
    let never = AtomicUsize::new(0);
    let check = verify::run("setsid sleep 8 & echo built", &dir("daemon"), &never).unwrap();
    assert!(
        check.ok && check.output.contains("built"),
        "{}",
        check.output
    );
    assert!(started.elapsed() < Duration::from_secs(5));
}

fn parallel(repo: &Path, tasks: &[&str]) -> Parallel {
    Parallel {
        repo: repo.to_path_buf(),
        tasks: tasks.iter().map(|t| t.to_string()).collect(),
        jobs: 1,
        agent: RECORDER.into(),
        verify: None,
        rules: false,
        model: None,
        default_model: None,
        plan: false,
        own_tools: false,
        permissions: Default::default(),
        root: repo.with_file_name("trees"),
    }
}

#[test]
fn parallel_tasks_use_the_chosen_model_and_mode() {
    let repo = committed("chosen");
    let mut options = parallel(&repo, &["go"]);
    options.model = Some("pro-9".into());
    options.plan = true;
    let report = run(&options).unwrap().remove(0);
    let log = fs::read_to_string(report.worktree.unwrap().join("requests.log")).unwrap();
    assert!(
        log.contains("session/set_model") && log.contains("pro-9"),
        "{log}"
    );
    assert!(
        log.contains("session/set_mode") && log.contains("plan"),
        "{log}"
    );
}

#[test]
fn one_broken_worktree_does_not_lose_the_other_reports() {
    let repo = committed("broken");
    let reports = run(&parallel(&repo, &["break it", "go"])).unwrap();
    assert_eq!(reports.len(), 2);
    assert!(reports[0].error.is_some(), "{reports:?}");
    assert_eq!(reports[1].error, None, "{reports:?}");
}
