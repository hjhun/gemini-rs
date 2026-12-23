use gemini_rs::policy::{Decision, ToolRequest, evaluate};
use std::fs;
use std::path::{Path, PathBuf};

fn workspace(name: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(dir.join("src")).unwrap();
    dir
}

fn command(line: &str) -> ToolRequest {
    ToolRequest {
        kind: "execute".into(),
        title: line.into(),
        ..ToolRequest::default()
    }
}

fn edit(path: impl Into<PathBuf>) -> ToolRequest {
    ToolRequest {
        kind: "edit".into(),
        title: "edit".into(),
        paths: vec![path.into()],
        ..ToolRequest::default()
    }
}

#[track_caller]
fn assert_denied(request: ToolRequest, ws: &Path) {
    let decision = evaluate(&request, ws);
    assert!(
        matches!(decision, Decision::Deny(_)),
        "{request:?} -> {decision:?}"
    );
}

#[test]
fn denies_destructive_commands() {
    let ws = workspace("destructive");
    for line in [
        "git push --force origin main",
        "git push -f",
        "git push --force-with-lease=main",
        "git push origin +HEAD:main",
        "git push origin :old-branch",
        "git -C sub push --force",
        "git reset --hard HEAD~3",
        "git clean -fdx",
        "rm -rf /",
        "rm -rf ~",
        "rm -fr $HOME/work",
        "rm -r ..",
        "rm -rf /etc",
        "rm --recursive --force *",
        "sudo apt-get install x",
        "mkfs.ext4 /dev/sda1",
        "dd if=/dev/zero of=/dev/sda",
        "make && git push -f",
        "echo ok; rm -rf /",
        "true | sudo tee /etc/hosts",
        "bash -c 'git reset --hard'",
        "FOO=1 env git push --force",
        "timeout 10 git push -f",
        "/usr/bin/git push --force",
        "ls\ngit push -f",
        "echo $(git reset --hard)",
    ] {
        assert_denied(command(line), &ws);
    }
}

#[test]
fn asks_for_ordinary_commands() {
    let ws = workspace("ordinary");
    for line in [
        "cargo test",
        "git status",
        "git push origin HEAD:refs/heads/topic",
        "git reset HEAD file.c",
        "git clean -n",
        "rm -rf build",
        "rm src/old.rs",
        "echo 'git push --force'",
        "grep -r \"sudo\" .",
    ] {
        assert_eq!(evaluate(&command(line), &ws), Decision::Ask, "{line}");
    }
}

#[test]
fn allows_asking_for_edits_inside_workspace() {
    let ws = workspace("inside");
    assert_eq!(evaluate(&edit("src/main.c"), &ws), Decision::Ask);
    assert_eq!(
        evaluate(&edit(ws.join("src/new/file.c")), &ws),
        Decision::Ask
    );
}

#[test]
fn denies_edits_outside_workspace_or_to_protected_files() {
    let ws = workspace("protected");
    for path in [
        "../outside.c",
        "src/../../outside.c",
        "/etc/passwd",
        ".git/hooks/pre-commit",
        ".env",
        "src/.env.local",
        ".ssh/id_rsa",
        ".gemini/settings.json",
    ] {
        assert_denied(edit(path), &ws);
    }
}

#[cfg(unix)]
#[test]
fn denies_edits_through_a_symlink_that_leaves_the_workspace() {
    let ws = workspace("symlink");
    std::os::unix::fs::symlink("/etc", ws.join("link")).unwrap();
    assert_denied(edit("link/passwd"), &ws);
}
