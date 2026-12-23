use gemini_rs::commands::{Command, parse};
use gemini_rs::render::{Markdown, diff};
use gemini_rs::{rules, snapshot, state, verify};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command as Process;
use std::sync::atomic::AtomicUsize;

fn dir(name: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn diff_marks_changes_and_keeps_context_small() {
    let old: String = (1..=50).map(|n| format!("line{n}\n")).collect();
    let out = diff(&old, &old.replace("line25\n", "changed\n"));
    assert!(
        out.contains("-line25\n") && out.contains("+changed\n"),
        "{out}"
    );
    assert!(
        out.contains(" line24\n") && !out.contains("line1\n"),
        "{out}"
    );
}

#[test]
fn markdown_is_styled_only_in_color() {
    let text = "# Title\nuse **bold** and `code`\n";
    let mut plain = Markdown::new(false);
    assert_eq!(plain.push(text) + &plain.finish(), text);
    let mut color = Markdown::new(true);
    let out = color.push(text) + &color.finish();
    assert!(out.contains("\x1b[1m") && !out.contains("**"), "{out:?}");
}

#[test]
fn markdown_keeps_code_blocks_verbatim_across_chunks() {
    let mut md = Markdown::new(true);
    let mut out = md.push("```c\nint **");
    out += &md.push("p;\n```\ntail");
    out += &md.finish();
    assert!(out.contains("int **p;") && out.ends_with("tail"), "{out:?}");
}

#[test]
fn parses_commands() {
    assert_eq!(parse("  "), Command::Empty);
    assert_eq!(parse("/quit"), Command::Quit);
    assert_eq!(parse("/help"), Command::Help);
    assert_eq!(parse("/model"), Command::Model(None));
    assert_eq!(parse("/model pro"), Command::Model(Some("pro".into())));
    assert_eq!(parse("/plan"), Command::Mode("plan"));
    assert_eq!(parse("/default"), Command::Mode("default"));
    assert_eq!(parse("/auto-edit"), Command::Mode("auto-edit"));
    assert_eq!(parse("/auto"), Command::Mode("auto"));
    assert_eq!(
        parse("/verify make test"),
        Command::Verify(Some("make test".into()))
    );
    assert_eq!(parse("/usage"), Command::Usage);
    assert_eq!(parse("/diff"), Command::Diff);
    assert_eq!(parse("/undo"), Command::Undo);
    assert_eq!(parse("/review"), Command::Review(None));
    assert_eq!(
        parse("/review locking"),
        Command::Review(Some("locking".into()))
    );
    assert_eq!(parse("/fix"), Command::Fix);
    assert_eq!(
        parse("/parallel tasks.txt"),
        Command::Parallel(Some("tasks.txt".into()))
    );
    assert_eq!(
        parse("/memory show"),
        Command::Prompt("/memory show".into())
    );
    assert_eq!(parse("fix it\n"), Command::Prompt("fix it".into()));
}

#[test]
fn remembers_the_last_session_of_each_workspace() {
    let root = dir("state");
    assert_eq!(state::last_session(&root, Path::new("/a")), None);
    state::save_session(&root, Path::new("/a"), "one").unwrap();
    state::save_session(&root, Path::new("/b"), "two").unwrap();
    state::save_session(&root, Path::new("/a"), "three").unwrap();
    assert_eq!(
        state::last_session(&root, Path::new("/a")).as_deref(),
        Some("three")
    );
    assert_eq!(
        state::last_session(&root, Path::new("/b")).as_deref(),
        Some("two")
    );
}

#[test]
fn check_runs_in_the_workspace_and_reports_output() {
    let root = dir("check");
    fs::write(root.join("marker"), "").unwrap();
    let never = AtomicUsize::new(0);
    assert!(verify::run("test -f marker", &root, &never).unwrap().ok);
    let failed = verify::run("echo out; echo err >&2; exit 3", &root, &never).unwrap();
    assert!(!failed.ok);
    assert!(
        failed.output.contains("out") && failed.output.contains("err"),
        "{}",
        failed.output
    );
}

#[test]
fn check_is_stopped_by_an_interrupt() {
    let started = std::time::Instant::now();
    let check = verify::run("sleep 30", &dir("stop"), &AtomicUsize::new(1)).unwrap();
    assert!(
        !check.ok && check.output.contains("interrupted"),
        "{}",
        check.output
    );
    assert!(started.elapsed().as_secs() < 10);
}

#[test]
fn preamble_has_working_rules_and_agents_md_when_gemini_md_is_missing() {
    let root = dir("rules");
    let plain = rules::preamble(&root);
    assert!(
        plain.contains("root cause") && !plain.contains("Tizen"),
        "{plain}"
    );
    fs::write(root.join("AGENTS.md"), "use tabs").unwrap();
    assert!(rules::preamble(&root).contains("use tabs"));
    fs::write(root.join("GEMINI.md"), "read by gemini itself").unwrap();
    assert!(!rules::preamble(&root).contains("use tabs"));
}

#[test]
fn suggests_a_check_for_known_project_kinds() {
    let root = dir("suggest");
    assert_eq!(rules::suggested_check(&root), None);
    fs::write(root.join("Cargo.toml"), "").unwrap();
    assert_eq!(rules::suggested_check(&root), Some("cargo test"));
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Process::new("git")
        .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(out.status.success(), "{args:?}: {out:?}");
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// A repository with a staged change, to check that the index is left alone.
fn repository(name: &str) -> PathBuf {
    let root = dir(name);
    git(&root, &["init", "-q"]);
    fs::write(root.join("kept.txt"), "one\n").unwrap();
    fs::write(root.join("gone.txt"), "bye\n").unwrap();
    git(&root, &["add", "."]);
    git(&root, &["commit", "-qm", "init"]);
    fs::write(root.join("kept.txt"), "mine\n").unwrap();
    git(&root, &["add", "kept.txt"]);
    root
}

#[test]
fn undo_restores_edited_deleted_and_new_files_without_touching_the_index() {
    let root = repository("undo");
    let index = git(&root, &["diff", "--cached"]);
    let before = snapshot::take(&root).unwrap();
    fs::write(root.join("kept.txt"), "agent\n").unwrap();
    fs::remove_file(root.join("gone.txt")).unwrap();
    fs::create_dir(root.join("sub")).unwrap();
    fs::write(root.join("sub/new.txt"), "new\n").unwrap();
    let after = snapshot::take(&root).unwrap();

    let shown = snapshot::diff(&root, &before, &after).unwrap();
    assert!(
        shown.contains("+agent") && shown.contains("new.txt"),
        "{shown}"
    );
    let files = snapshot::restore(&root, &before, &after).unwrap();
    assert_eq!(files.len(), 3, "{files:?}");
    assert_eq!(fs::read_to_string(root.join("kept.txt")).unwrap(), "mine\n");
    assert_eq!(fs::read_to_string(root.join("gone.txt")).unwrap(), "bye\n");
    assert!(!root.join("sub/new.txt").exists());
    assert_eq!(git(&root, &["diff", "--cached"]), index);
}

#[test]
fn undo_refuses_to_overwrite_work_done_since() {
    let root = repository("undo-later");
    let before = snapshot::take(&root).unwrap();
    fs::write(root.join("kept.txt"), "agent\n").unwrap();
    let after = snapshot::take(&root).unwrap();
    fs::write(root.join("kept.txt"), "my later work\n").unwrap();
    assert!(snapshot::restore(&root, &before, &after).is_err());
    assert_eq!(
        fs::read_to_string(root.join("kept.txt")).unwrap(),
        "my later work\n"
    );
}

#[test]
fn compares_the_workspace_with_the_last_commit() {
    let root = repository("head");
    fs::write(root.join("untracked.txt"), "u\n").unwrap();
    let head = snapshot::head(&root).unwrap();
    let now = snapshot::take(&root).unwrap();
    let shown = snapshot::diff(&root, &head, &now).unwrap();
    assert!(
        shown.contains("+mine") && shown.contains("untracked.txt"),
        "{shown}"
    );
}

#[cfg(unix)]
#[test]
fn does_not_send_an_agents_md_that_points_outside_the_workspace() {
    let root = dir("rules-link");
    let secret = dir("rules-link-outside").join("secret");
    fs::write(&secret, "TOP-SECRET").unwrap();
    std::os::unix::fs::symlink(&secret, root.join("AGENTS.md")).unwrap();
    let sent = rules::preamble(&root);
    assert!(
        sent.contains("root cause") && !sent.contains("TOP-SECRET"),
        "{sent}"
    );
}

/// A workspace with an AGENTS.md, and a home for gemini-rs's own prompt.
fn prompting(name: &str, own: Option<&str>) -> (PathBuf, PathBuf) {
    let root = dir(name);
    let (workspace, home) = (root.join("ws"), root.join("home"));
    fs::create_dir_all(home.join(".gemini-rs")).unwrap();
    fs::create_dir_all(&workspace).unwrap();
    fs::write(workspace.join("AGENTS.md"), "repository says tabs\n").unwrap();
    if let Some(text) = own {
        fs::write(home.join(".gemini-rs/system.md"), text).unwrap();
    }
    (workspace, home)
}

#[test]
fn the_built_in_prompt_names_the_tools_as_the_model_sees_them() {
    let (ws, home) = prompting("prompt-built-in", None);
    let prompt = rules::system_prompt(&ws, &home, "grs", true).unwrap();
    assert!(prompt.text.contains("mcp_grs_read"), "{}", prompt.text);
    assert!(
        prompt.text.contains("mcp_grs_run_command"),
        "{}",
        prompt.text
    );
    assert!(!prompt.text.contains("${rs}"), "{}", prompt.text);
    assert!(prompt.text.contains("repository says tabs"));
    assert!(prompt.warning.is_none());
    // An ACP session has no such tool.
    let session = rules::system_prompt(&ws, &home, "rs", true).unwrap();
    assert!(!session.text.contains("read_outside"), "{}", session.text);
}

#[test]
fn the_users_prompt_replaces_the_built_in_one_and_keeps_agents_md() {
    let own = "mine: ${rs}read\n${AgentSkills}\n";
    let (ws, home) = prompting("prompt-own", Some(own));
    let prompt = rules::system_prompt(&ws, &home, "rs", true).unwrap();
    assert!(
        prompt.text.starts_with("mine: mcp_rs_read\n"),
        "{}",
        prompt.text
    );
    assert!(!prompt.text.contains("Working rules"), "{}", prompt.text);
    assert!(prompt.text.contains("repository says tabs"));
    assert!(prompt.warning.is_none());
    let bare = rules::system_prompt(&ws, &home, "rs", false).unwrap();
    assert!(!bare.text.contains("repository says tabs"));
}

#[test]
fn a_prompt_without_skills_is_used_with_a_warning() {
    let (ws, home) = prompting("prompt-no-skills", Some("mine\n"));
    let prompt = rules::system_prompt(&ws, &home, "rs", true).unwrap();
    assert!(prompt.warning.unwrap().contains("${AgentSkills}"));
}

#[test]
fn an_unusable_prompt_file_is_an_error_not_the_built_in_one() {
    let (ws, home) = prompting("prompt-empty", Some("  \n"));
    let error = rules::system_prompt(&ws, &home, "rs", true).unwrap_err();
    assert!(error.to_string().contains("system.md"), "{error}");
    fs::remove_file(home.join(".gemini-rs/system.md")).unwrap();
    fs::create_dir(home.join(".gemini-rs/system.md")).unwrap();
    assert!(rules::system_prompt(&ws, &home, "rs", true).is_err());
}
