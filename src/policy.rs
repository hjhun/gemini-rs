use std::path::{Component, Path, PathBuf};

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ToolRequest {
    pub kind: String,
    pub title: String,
    pub paths: Vec<PathBuf>,
    pub diffs: Vec<FileDiff>,
    /// What the agent says about the call, such as where a command runs.
    pub detail: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FileDiff {
    pub path: PathBuf,
    pub old: String,
    pub new: String,
}

/// There is deliberately no `Allow`: every call is either refused or shown to
/// the user, so a command this module fails to understand still needs a yes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    Ask,
    Deny(String),
}

pub fn evaluate(request: &ToolRequest, workspace: &Path) -> Decision {
    let reason = match request.kind.as_str() {
        "execute" => {
            let base = directory(&request.detail)
                .map_or_else(|| workspace.to_path_buf(), |dir| workspace.join(dir));
            denied_command(&request.title, workspace, &base, 0)
        }
        "edit" | "delete" | "move" => request.paths.iter().find_map(|p| denied_path(p, workspace)),
        _ => None,
    };
    reason.map_or(Decision::Ask, Decision::Deny)
}

/// The directory a command runs in, from the way gemini-cli describes one.
pub fn directory(detail: &str) -> Option<&str> {
    let inside = detail.strip_prefix('[')?.split(']').next()?;
    inside
        .strip_prefix("in ")
        .or_else(|| inside.strip_prefix("current working directory "))
}

/// Splits a shell line into simple commands of unquoted words. This is not a
/// shell parser; it only has to be good enough to spot obvious damage.
fn split_commands(line: &str) -> Vec<Vec<String>> {
    let mut commands = vec![Vec::new()];
    let mut word: Option<String> = None;
    let mut quote: Option<char> = None;
    let mut chars = line.chars().peekable();
    let mut redirected = false;
    // The word after a redirection names a file, not an argument.
    let finish = |commands: &mut Vec<Vec<String>>, word: Option<String>, skip: &mut bool| {
        if let Some(word) = word
            && !std::mem::take(skip)
        {
            commands.last_mut().unwrap().push(word);
        }
    };
    while let Some(c) = chars.next() {
        match (quote, c) {
            (Some(q), _) if c == q => quote = None,
            (Some('"'), '\\') | (None, '\\') => {
                if let Some(next) = chars.next() {
                    word.get_or_insert_default().push(next);
                }
            }
            (Some(_), _) => word.get_or_insert_default().push(c),
            (None, '\'' | '"') => {
                quote = Some(c);
                word.get_or_insert_default();
            }
            (None, '<' | '>') => {
                // In `2>log` the number belongs to the redirection.
                let number = word
                    .as_ref()
                    .is_some_and(|w| w.chars().all(|c| c.is_ascii_digit()));
                if number {
                    word = None;
                }
                finish(&mut commands, word.take(), &mut redirected);
                while chars
                    .next_if(|c| matches!(c, '<' | '>' | '&' | '|'))
                    .is_some()
                {}
                redirected = true;
            }
            (None, ';' | '&' | '|' | '\n' | '(' | ')' | '`') => {
                finish(&mut commands, word.take(), &mut redirected);
                redirected = false;
                commands.push(Vec::new());
            }
            (None, c) if c.is_whitespace() => {
                finish(&mut commands, word.take(), &mut redirected);
            }
            (None, _) => word.get_or_insert_default().push(c),
        }
    }
    finish(&mut commands, word.take(), &mut redirected);
    commands.retain(|words| !words.is_empty());
    commands
}

/// Drops leading assignments and wrappers so that the real program is first.
fn strip_wrappers(mut words: &[String]) -> &[String] {
    while let Some(first) = words.first() {
        let skip = match first.as_str() {
            "env" | "command" | "nohup" | "time" | "nice" | "exec" | "xargs" | "then" | "do"
            | "$" => 1,
            "timeout" => 2,
            w if w.contains('=') && !w.starts_with('-') => 1,
            _ => break,
        };
        words = words.get(skip..).unwrap_or_default();
    }
    words
}

/// True for `-x` style flag clusters containing `flag`.
fn has_short_flag(args: &[String], flag: char) -> bool {
    args.iter()
        .any(|a| a.starts_with('-') && !a.starts_with("--") && a.contains(flag))
}

fn denied_command(line: &str, workspace: &Path, base: &Path, depth: u8) -> Option<String> {
    split_commands(line).iter().find_map(|words| {
        let words = strip_wrappers(words);
        let (program, args) = words.split_first()?;
        let program = program.rsplit('/').next().unwrap_or(program);
        match program {
            "sudo" | "su" | "doas" => Some("privilege escalation".into()),
            "shutdown" | "reboot" | "poweroff" => Some("stops the machine".into()),
            p if p.starts_with("mkfs") => Some("formats a filesystem".into()),
            "dd" if args.iter().any(|a| a.starts_with("of=/dev/")) => {
                Some("writes to a device".into())
            }
            "git" => denied_git(args),
            "rm" => denied_rm(args, workspace, base),
            "sh" | "bash" | "zsh" if depth < 4 => {
                let flag = args
                    .iter()
                    .position(|a| a.starts_with('-') && a.ends_with('c'))?;
                denied_command(args.get(flag + 1)?, workspace, base, depth + 1)
            }
            _ => None,
        }
    })
}

/// Skips the global options that precede the subcommand.
fn skip_git_options(mut args: &[String]) -> &[String] {
    while let Some(first) = args.first() {
        let skip = match first.as_str() {
            "-C" | "-c" => 2,
            a if a.starts_with('-') => 1,
            _ => break,
        };
        args = args.get(skip..).unwrap_or_default();
    }
    args
}

fn denied_git(args: &[String]) -> Option<String> {
    let (subcommand, args) = skip_git_options(args).split_first()?;
    let has = |long: &str| args.iter().any(|a| a.starts_with(long));
    match subcommand.as_str() {
        "push"
            if has("--force")
                || has("--mirror")
                || has("--delete")
                || has_short_flag(args, 'f')
                || has_short_flag(args, 'd')
                || args.iter().any(|a| a.starts_with(['+', ':'])) =>
        {
            Some("rewrites or deletes remote history".into())
        }
        "reset" if has("--hard") => Some("discards local changes".into()),
        "clean" if has("--force") || has_short_flag(args, 'f') => {
            Some("deletes untracked files".into())
        }
        _ => None,
    }
}

fn denied_rm(args: &[String], workspace: &Path, base: &Path) -> Option<String> {
    let recursive = args.iter().any(|a| a == "--recursive")
        || has_short_flag(args, 'r')
        || has_short_flag(args, 'R');
    if !recursive {
        return None;
    }
    args.iter()
        .filter(|a| !a.starts_with('-'))
        .any(|target| {
            // Globs over everything, and anything the shell expands before we
            // can know where it points.
            matches!(target.as_str(), "*" | "." | "./" | "./*")
                || target.starts_with(['~', '$'])
                || !is_below(&base.join(target), workspace)
        })
        .then(|| "recursive delete of the workspace or beyond".into())
}

/// Resolves `..` and the symlinks of whatever part of `path` already exists.
fn resolve(path: &Path, workspace: &Path) -> PathBuf {
    let mut resolved = PathBuf::new();
    for component in workspace.join(path).components() {
        match component {
            Component::ParentDir => {
                resolved.pop();
            }
            Component::CurDir => {}
            other => resolved.push(other),
        }
        if let Ok(real) = resolved.canonicalize() {
            resolved = real;
        }
    }
    resolved
}

/// Strictly below the workspace: the workspace root itself does not count.
fn is_below(path: &Path, workspace: &Path) -> bool {
    let root = resolve(workspace, workspace);
    let target = resolve(path, workspace);
    target != root && target.starts_with(&root)
}

/// The simple commands of a shell line, without wrappers such as `env`.
pub(crate) fn simple_commands(line: &str) -> Vec<String> {
    split_commands(line)
        .iter()
        .map(|words| strip_wrappers(words).join(" "))
        .collect()
}

/// The workspace itself or somewhere below it.
pub(crate) fn is_within(path: &Path, workspace: &Path) -> bool {
    resolve(path, workspace).starts_with(resolve(workspace, workspace))
}

/// `path` as seen from the workspace root, if it is inside.
pub(crate) fn relative(path: &Path, workspace: &Path) -> Option<PathBuf> {
    let target = resolve(path, workspace);
    let relative = target.strip_prefix(resolve(workspace, workspace)).ok()?;
    Some(relative.to_path_buf())
}

fn denied_path(path: &Path, workspace: &Path) -> Option<String> {
    if !is_below(path, workspace) {
        return Some(format!("{} is outside the workspace", path.display()));
    }
    let root = resolve(workspace, workspace);
    let target = resolve(path, workspace);
    let protected = is_protected(target.strip_prefix(&root).ok()?);
    protected.then(|| format!("{} is a protected file", path.display()))
}

/// Files that hold secrets or control the tools, judged by a path inside the
/// workspace.
pub fn is_protected(path: &Path) -> bool {
    path.components().any(|c| {
        let name = c.as_os_str().to_string_lossy();
        // .gemini holds the settings that could switch approvals off.
        matches!(
            name.as_ref(),
            ".git" | ".ssh" | ".gemini" | ".env" | ".gemini-rs.json"
        ) || name.starts_with(".env.")
    })
}
