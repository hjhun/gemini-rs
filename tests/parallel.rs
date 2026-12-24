#![cfg(unix)]
use gemini_rs::parallel::{Parallel, run};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(out.status.success(), "{args:?}: {out:?}");
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn repo(name: &str) -> (PathBuf, PathBuf) {
    let base = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
    let _ = fs::remove_dir_all(&base);
    let repo = base.join("repo");
    fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    fs::write(repo.join("a.txt"), "a\n").unwrap();
    git(&repo, &["add", "a.txt"]);
    git(&repo, &["commit", "-qm", "init"]);
    (repo, base.join("trees"))
}

#[test]
fn runs_each_task_in_its_own_worktree_and_keeps_only_changed_ones() {
    let (repo, root) = repo("parallel");
    let options = Parallel {
        repo: repo.clone(),
        tasks: vec!["alpha".into(), "beta".into(), "do nothing".into()],
        jobs: 2,
        agent: concat!(env!("CARGO_MANIFEST_DIR"), "/tests/parallel-agent.sh").into(),
        verify: Some("grep -q alpha result.txt".into()),
        rules: true,
        model: None,
        default_model: None,
        plan: false,
        own_tools: false,
        permissions: Default::default(),
        root,
    };
    let reports = run(&options).unwrap();
    assert_eq!(reports.len(), 3);
    for (report, verified) in reports.iter().zip([Some(true), Some(false)]) {
        assert_eq!(report.error, None, "{report:?}");
        assert_eq!(report.verified, verified, "{report:?}");
        assert_eq!(report.changed, ["result.txt"]);
        let tree = report.worktree.as_ref().unwrap();
        assert!(
            fs::read_to_string(tree.join("result.txt"))
                .unwrap()
                .contains(&report.task)
        );
    }
    assert_eq!(reports[2].worktree, None);
    assert!(
        !repo.join("result.txt").exists(),
        "the main checkout must be untouched"
    );
    let branches = git(&repo, &["branch", "--list", "gemini-rs/*"]);
    assert_eq!(branches.lines().count(), 2, "{branches}");
}

#[test]
fn refuses_a_directory_that_is_not_a_repository() {
    let dir = std::env::temp_dir().join(format!("gemini-rs-norepo-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let options = Parallel {
        repo: dir.clone(),
        tasks: vec!["x".into()],
        jobs: 1,
        agent: "/bin/false".into(),
        verify: None,
        rules: true,
        model: None,
        default_model: None,
        plan: false,
        own_tools: false,
        permissions: Default::default(),
        root: dir.join("trees"),
    };
    assert!(run(&options).is_err());
    fs::remove_dir_all(dir).unwrap();
}
