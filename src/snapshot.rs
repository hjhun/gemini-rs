use crate::policy::is_protected;
use serde_json::{Value, json};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};

/// The files of a git workspace at one moment, ignored ones excepted.
#[derive(Debug, Clone)]
pub struct Snapshot {
    tree: String,
    /// Untracked paths that were ignored then; whole directories end in `/`.
    ignored: Vec<String>,
}

/// Two snapshots are the same if the files git looks after are.
impl PartialEq for Snapshot {
    fn eq(&self, other: &Self) -> bool {
        self.tree == other.tree
    }
}

impl Eq for Snapshot {}

impl Snapshot {
    pub(crate) fn to_json(&self) -> Value {
        json!({"tree": self.tree, "ignored": self.ignored})
    }

    pub(crate) fn from_json(value: &Value) -> Option<Self> {
        Some(Self {
            tree: value["tree"].as_str()?.to_string(),
            ignored: value["ignored"]
                .as_array()?
                .iter()
                .map(|path| path.as_str().map(String::from))
                .collect::<Option<_>>()?,
        })
    }
}

fn root(workspace: &Path) -> io::Result<PathBuf> {
    let root = git(workspace, None, &["rev-parse", "--show-toplevel"])?;
    Ok(PathBuf::from(root.trim_end()))
}

fn git(dir: &Path, index: Option<&Path>, args: &[&str]) -> io::Result<String> {
    let mut command = Command::new("git");
    command.args(args).current_dir(dir);
    if let Some(index) = index {
        command.env("GIT_INDEX_FILE", index);
    }
    let out = command.output()?;
    if !out.status.success() {
        let message = String::from_utf8_lossy(&out.stderr);
        return Err(io::Error::other(format!("git: {}", message.trim())));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// A throwaway index, so that the user's staged changes are never touched.
struct Index(PathBuf);

impl Index {
    fn new(workspace: &Path) -> io::Result<Self> {
        static COUNT: AtomicUsize = AtomicUsize::new(0);
        let dir = git(workspace, None, &["rev-parse", "--absolute-git-dir"])?;
        let dir = Path::new(dir.trim_end());
        let number = COUNT.fetch_add(1, Ordering::Relaxed);
        let path = dir.join(format!("gemini-rs-index-{}-{number}", std::process::id()));
        // Starting from the real index saves hashing unchanged files.
        match fs::copy(dir.join("index"), &path) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
            _ => Ok(Self(path)),
        }
    }
}

impl Drop for Index {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

pub fn take(workspace: &Path) -> io::Result<Snapshot> {
    let index = Index::new(workspace)?;
    git(workspace, Some(&index.0), &["add", "-A", "."])?;
    let tree = git(workspace, Some(&index.0), &["write-tree"])?;
    let args = [
        "ls-files",
        "-z",
        "--others",
        "--ignored",
        "--exclude-standard",
        "--directory",
    ];
    let ignored = git(&root(workspace)?, None, &args)?;
    Ok(Snapshot {
        tree: tree.trim().to_string(),
        ignored: ignored.split_terminator('\0').map(String::from).collect(),
    })
}

/// The last commit, as a snapshot to compare against. In a repository without
/// one, that is nothing at all.
pub fn head(workspace: &Path) -> io::Result<Snapshot> {
    let committed = git(workspace, None, &["rev-parse", "-q", "--verify", "HEAD"]).is_ok();
    let tree = if committed {
        git(workspace, None, &["rev-parse", "HEAD^{tree}"])?
    } else {
        git(workspace, None, &["hash-object", "-t", "tree", "/dev/null"])?
    };
    Ok(Snapshot {
        tree: tree.trim().to_string(),
        ignored: Vec::new(),
    })
}

pub fn diff(workspace: &Path, from: &Snapshot, to: &Snapshot) -> io::Result<String> {
    let args = ["diff", "--no-color", "--no-ext-diff", &from.tree, &to.tree];
    git(workspace, None, &args)
}

/// The diff to hand to a reviewer, and the files left out of it.
pub fn review_diff(
    workspace: &Path,
    from: &Snapshot,
    to: &Snapshot,
) -> io::Result<(String, Vec<String>)> {
    let root = root(workspace)?;
    let names = [
        "diff",
        "--name-only",
        "-z",
        "--no-renames",
        &from.tree,
        &to.tree,
    ];
    let omitted: Vec<String> = git(&root, None, &names)?
        .split_terminator('\0')
        .filter(|name| is_protected(Path::new(name)))
        .map(String::from)
        .collect();
    let excluded: Vec<String> = omitted
        .iter()
        .map(|name| format!(":(top,exclude,literal){name}"))
        .collect();
    let mut args = vec![
        "diff",
        "--no-color",
        "--no-ext-diff",
        "--no-renames",
        &from.tree,
        &to.tree,
        "--",
        ":(top)",
    ];
    args.extend(excluded.iter().map(String::as_str));
    Ok((git(&root, None, &args)?, omitted))
}

/// Puts the files back to `before`, refusing if anything changed after `after`.
/// Returns the files it touched.
pub fn restore(workspace: &Path, before: &Snapshot, after: &Snapshot) -> io::Result<Vec<String>> {
    if take(workspace)? != *after {
        return Err(io::Error::other(
            "files changed since that turn; nothing was undone",
        ));
    }
    let root = root(workspace)?;
    let root = root.as_path();
    let args = [
        "diff-tree",
        "-r",
        "-z",
        "--no-renames",
        "--name-status",
        &before.tree,
        &after.tree,
    ];
    let listing = git(root, None, &args)?;
    let mut fields = listing.split_terminator('\0');
    let (mut added, mut changed) = (Vec::new(), Vec::new());
    while let (Some(status), Some(path)) = (fields.next(), fields.next()) {
        if status == "A" {
            // It may only look new because the turn changed what is ignored.
            let was_there = before
                .ignored
                .iter()
                .any(|e| path == e || (e.ends_with('/') && path.starts_with(e.as_str())));
            if !was_there {
                added.push(path);
            }
        } else {
            changed.push(path);
        }
    }
    // New files go first: one may stand where an old directory has to return.
    for path in &added {
        fs::remove_file(root.join(path))?;
    }
    if !changed.is_empty() {
        let index = Index::new(root)?;
        git(root, Some(&index.0), &["read-tree", &before.tree])?;
        let mut args = vec!["checkout-index", "-f", "--"];
        args.extend(&changed);
        git(root, Some(&index.0), &args)?;
    }
    Ok(added.into_iter().chain(changed).map(String::from).collect())
}
