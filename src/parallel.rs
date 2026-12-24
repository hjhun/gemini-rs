use crate::permissions::Permissions;
use crate::process::INTERRUPTS;
use crate::session::{self, Setup};
use crate::ui::TerminalUi;
use crate::verify::{self, prompt_verified};
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, PoisonError};
use std::thread;
use std::time::{SystemTime, UNIX_EPOCH};

const RETRIES: u32 = 2;

pub struct Parallel {
    pub repo: PathBuf,
    pub tasks: Vec<String>,
    pub jobs: usize,
    pub agent: String,
    pub verify: Option<String>,
    /// Whether to add gemini-rs's working rules.
    pub rules: bool,
    pub model: Option<String>,
    pub default_model: Option<String>,
    /// Read-only planning, as chosen for the main session.
    pub plan: bool,
    /// Whether the model uses gemini-rs's tools.
    pub own_tools: bool,
    pub permissions: Permissions,
    /// Worktrees are created below this directory.
    pub root: PathBuf,
}

#[derive(Debug)]
pub struct Report {
    pub task: String,
    pub branch: String,
    /// `None` once an unchanged worktree has been removed.
    pub worktree: Option<PathBuf>,
    pub changed: Vec<String>,
    pub verified: Option<bool>,
    pub error: Option<String>,
}

fn git(dir: &Path, args: &[&str]) -> io::Result<String> {
    let out = Command::new("git").args(args).current_dir(dir).output()?;
    if !out.status.success() {
        let message = String::from_utf8_lossy(&out.stderr);
        return Err(io::Error::other(format!(
            "git {}: {}",
            args.join(" "),
            message.trim()
        )));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Files that differ from `base`, committed or not.
fn changed(tree: &Path, base: &str) -> io::Result<Vec<String>> {
    let committed = git(tree, &["diff", "--name-only", base, "HEAD"])?;
    let tracked = git(tree, &["diff", "--name-only", "HEAD"])?;
    let untracked = git(tree, &["ls-files", "--others", "--exclude-standard"])?;
    let mut files: Vec<String> = [committed, tracked, untracked]
        .iter()
        .flat_map(|list| list.lines().map(String::from))
        .collect();
    files.sort();
    files.dedup();
    Ok(files)
}

fn work(options: &Parallel, label: &str, tree: &Path, report: &mut Report) -> io::Result<()> {
    let setup = Setup {
        agent: options.agent.clone(),
        verbose: false,
        own_tools: options.own_tools,
        rules: options.rules,
        delegate: false,
        model: None,
        default_model: options.default_model.clone(),
    };
    let ui = || TerminalUi::new(Some(label.to_string()));
    let mut client = session::open(&setup, tree, ui, &INTERRUPTS)?;
    client.permissions = options.permissions.clone();
    client.check = options.verify.clone();
    if options.plan {
        client.set_mode("plan")?;
    }
    if let Some(model) = &options.model {
        client.set_model(model)?;
    }
    let mut run_check = options
        .verify
        .as_deref()
        .map(|command| move || verify::run(command, tree, &INTERRUPTS));
    let check = run_check
        .as_mut()
        .map(|c| c as &mut dyn FnMut() -> io::Result<verify::Check>);
    let turn = prompt_verified(&mut client, &report.task, check, RETRIES);
    client.ui.finish();
    let turn = turn?;
    report.verified = turn.verified;
    if turn.stop != "end_turn" {
        report.error = Some(format!("turn stopped: {}", turn.stop));
    }
    Ok(())
}

/// Records what a task changed and removes its worktree if it changed nothing.
fn settle(options: &Parallel, base: &str, tree: &Path, report: &mut Report) -> io::Result<()> {
    report.changed = changed(tree, base)?;
    if report.changed.is_empty() {
        let path = tree.display().to_string();
        git(&options.repo, &["worktree", "remove", "--force", &path])?;
        git(&options.repo, &["branch", "-q", "-D", &report.branch])?;
        report.worktree = None;
    }
    Ok(())
}

/// Runs every task with its own agent in its own worktree of `repo`'s HEAD.
/// Nothing is merged: the results stay on their branches.
pub fn run(options: &Parallel) -> io::Result<Vec<Report>> {
    let base = git(&options.repo, &["rev-parse", "HEAD"])?;
    let base = base.trim();
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let mut reports = Vec::new();
    // git locks the repository, so the worktrees are made one at a time.
    for (index, task) in options.tasks.iter().enumerate() {
        let name = format!("{stamp}-{}-{}", std::process::id(), index + 1);
        let branch = format!("gemini-rs/{name}");
        let tree = options.root.join(&name);
        let path = tree.display().to_string();
        let added = std::fs::create_dir_all(&options.root).and_then(|()| {
            git(
                &options.repo,
                &["worktree", "add", "-q", "-b", &branch, &path, base],
            )
        });
        reports.push(Mutex::new(Report {
            task: task.clone(),
            branch,
            worktree: added.is_ok().then_some(tree),
            changed: Vec::new(),
            verified: None,
            error: added.err().map(|e| e.to_string()),
        }));
    }
    let next = AtomicUsize::new(0);
    thread::scope(|scope| {
        for _ in 0..options.jobs.clamp(1, reports.len().max(1)) {
            scope.spawn(|| {
                loop {
                    let index = next.fetch_add(1, Ordering::SeqCst);
                    let Some(slot) = reports.get(index) else {
                        break;
                    };
                    let mut report = slot.lock().unwrap_or_else(PoisonError::into_inner);
                    let Some(tree) = report.worktree.clone() else {
                        continue;
                    };
                    if INTERRUPTS.load(Ordering::SeqCst) > 0 {
                        report.error = Some("not started: interrupted".into());
                        continue;
                    }
                    let label = format!("task {}", index + 1);
                    if let Err(e) = work(options, &label, &tree, &mut report) {
                        report.error = Some(e.to_string());
                    }
                }
            });
        }
    });
    let mut reports: Vec<Report> = reports
        .into_iter()
        .map(|r| r.into_inner().unwrap_or_else(PoisonError::into_inner))
        .collect();
    for report in &mut reports {
        let Some(tree) = report.worktree.clone() else {
            continue;
        };
        // A worktree that cannot be examined is kept for the user to look at.
        if let Err(e) = settle(options, base, &tree, report) {
            report.error.get_or_insert(e.to_string());
        }
    }
    Ok(reports)
}
