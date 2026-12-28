//! gemini-rs's own file and command tools. gemini-cli runs the model; what the
//! model does to the machine happens here.
use crate::guard;
use crate::policy::{self, FileDiff, ToolRequest};
use crate::verify;
use regex::Regex;
use serde_json::{Value, json};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicUsize;
use std::time::Duration;

/// Most text one result brings back into the context.
pub const LIMIT: usize = 30_000;
const LINES: usize = 2000;
const LINE: usize = 2000;
const MATCHES: usize = 200;
const LARGEST: u64 = 10 * 1024 * 1024;
const TIMEOUT: u64 = 120;
const LONGEST: u64 = 600;

pub enum Job {
    Read {
        path: PathBuf,
        offset: usize,
        limit: usize,
    },
    List(PathBuf),
    Search {
        root: PathBuf,
        pattern: Regex,
        glob: Option<String>,
    },
    Find {
        root: PathBuf,
        glob: String,
    },
    Write {
        path: PathBuf,
        content: String,
    },
    Run {
        command: String,
        directory: PathBuf,
        timeout: Duration,
    },
    /// A command that is not waited for.
    Start {
        command: String,
        directory: PathBuf,
    },
    /// An image or PDF, shown to the model as it is.
    Attach {
        path: PathBuf,
        mime: &'static str,
    },
}

/// The kinds of binary file the model can look at.
fn media(path: &Path) -> Option<&'static str> {
    let extension = path.extension()?.to_str()?.to_ascii_lowercase();
    Some(match extension.as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "pdf" => "application/pdf",
        _ => return None,
    })
}

fn crlf(text: &str) -> bool {
    text.contains("\r\n") && text.matches('\n').count() == text.matches("\r\n").count()
}

/// The model sees lines without their `\r`, so what it writes into a file with
/// CRLF line ends gets them back.
fn like(old: &str, new: String) -> String {
    if crlf(old) {
        new.replace("\r\n", "\n").replace('\n', "\r\n")
    } else {
        new
    }
}

/// The content block that carries an image or PDF to the model.
pub fn attachment(path: &Path, mime: &str) -> Result<Value, String> {
    let size = fs::metadata(path).map_err(|e| e.to_string())?;
    if !size.is_file() || size.len() > LARGEST {
        return Err("not a regular file, or too large".into());
    }
    let data = base64(&fs::read(path).map_err(|e| e.to_string())?);
    Ok(if mime == "application/pdf" {
        let uri = format!("file://{}", path.display());
        json!({"type": "resource", "resource": {"uri": uri, "mimeType": mime, "blob": data}})
    } else {
        json!({"type": "image", "mimeType": mime, "data": data})
    })
}

fn base64(bytes: &[u8]) -> String {
    const SET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let group = (0..3).fold(0u32, |all, i| {
            all << 8 | u32::from(chunk.get(i).copied().unwrap_or(0))
        });
        for i in 0..4 {
            out.push(if i <= chunk.len() {
                SET[(group >> (18 - 6 * i) & 63) as usize] as char
            } else {
                '='
            });
        }
    }
    out
}

/// What a call would do, described for the policy and the user.
pub struct Call {
    pub request: ToolRequest,
    pub job: Job,
}

fn text(args: &Value, name: &str) -> Result<String, String> {
    args[name]
        .as_str()
        .map(String::from)
        .ok_or_else(|| format!("{name} must be a string"))
}

fn number(args: &Value, name: &str, or: u64) -> u64 {
    args[name].as_u64().unwrap_or(or)
}

fn request(kind: &str, title: String, path: &Path) -> ToolRequest {
    ToolRequest {
        kind: kind.into(),
        title,
        paths: vec![path.to_path_buf()],
        ..ToolRequest::default()
    }
}

/// The content to change, or why it cannot be read.
fn current(path: &Path) -> Result<String, String> {
    match fs::metadata(path) {
        Ok(meta) if !meta.is_file() => return Err("not a regular file".into()),
        Ok(meta) if meta.len() > LARGEST => return Err("the file is too large".into()),
        _ => {}
    }
    let content = fs::read_to_string(path).map_err(|e| e.to_string())?;
    if content.contains('\0') {
        return Err("the file is binary".into());
    }
    Ok(content)
}

/// Refuses content that stands for code it leaves out.
fn complete(old: &str, new: &str) -> Result<(), String> {
    match guard::left_out(old, new) {
        Some(line) => Err(format!(
            "{line:?} stands for code that is left out; write the code itself, or \
             change less of the file with edit"
        )),
        None => Ok(()),
    }
}

fn write_call(shown: &str, path: PathBuf, old: String, new: String) -> Call {
    let mut request = request("edit", format!("edit {shown}"), &path);
    request.diffs.push(FileDiff {
        path: path.clone(),
        old,
        new: new.clone(),
    });
    Call {
        request,
        job: Job::Write { path, content: new },
    }
}

pub fn prepare(name: &str, args: &Value, workspace: &Path) -> Result<Call, String> {
    let shown = args["path"].as_str().unwrap_or(".").to_string();
    let path = workspace.join(&shown);
    let kind = if name == "read_outside" {
        "read_outside"
    } else {
        "read"
    };
    let read = |title: &str, job| {
        Ok(Call {
            request: request(kind, format!("{title} {shown}"), &path),
            job,
        })
    };
    match name {
        "read" | "read_outside" => {
            text(args, "path")?;
            if let Some(mime) = media(&path) {
                let job = Job::Attach {
                    path: path.clone(),
                    mime,
                };
                return read("read", job);
            }
            let job = Job::Read {
                path: path.clone(),
                offset: number(args, "offset", 1).max(1) as usize,
                limit: number(args, "limit", LINES as u64) as usize,
            };
            read("read", job)
        }
        "list" => read("list", Job::List(path.clone())),
        "search" => {
            let pattern = Regex::new(&text(args, "pattern")?).map_err(|e| e.to_string())?;
            let job = Job::Search {
                root: path.clone(),
                pattern,
                glob: args["glob"].as_str().map(String::from),
            };
            read("search", job)
        }
        "find_files" => {
            let job = Job::Find {
                root: path.clone(),
                glob: text(args, "pattern")?,
            };
            read("find files in", job)
        }
        "write" => {
            text(args, "path")?;
            let content = text(args, "content")?;
            let old = if path.exists() {
                current(&path)?
            } else {
                String::new()
            };
            complete(&old, &content)?;
            let content = like(&old, content);
            Ok(write_call(&shown, path, old, content))
        }
        "edit" => {
            text(args, "path")?;
            let (from, to) = (text(args, "old_string")?, text(args, "new_string")?);
            let old = current(&path)?;
            complete(&from, &to)?;
            let (from, to) = (like(&old, from), like(&old, to));
            let found = if from.is_empty() {
                0
            } else {
                old.matches(&from).count()
            };
            let all = args["replace_all"].as_bool().unwrap_or(false);
            match found {
                0 => Err(match guard::close(&old, &from) {
                    Some(lines) => format!(
                        "old_string was not found. It differs, perhaps only in whitespace, \
                         from {lines}Copy it exactly."
                    ),
                    None => "old_string was not found; read the file again".into(),
                }),
                n if n > 1 && !all => Err(format!(
                    "old_string occurs {n} times; include more lines or set replace_all"
                )),
                _ => {
                    let new = old.replace(&from, &to);
                    Ok(write_call(&shown, path, old, new))
                }
            }
        }
        "run_command" => {
            let command = text(args, "command")?;
            let inside = args["directory"].as_str();
            let directory = workspace.join(inside.unwrap_or("."));
            if !directory.is_dir() {
                return Err(format!("no such directory: {}", directory.display()));
            }
            let seconds = number(args, "timeout_seconds", TIMEOUT).clamp(1, LONGEST);
            let background = args["background"].as_bool().unwrap_or(false);
            let mut detail = inside.map_or(String::new(), |d| format!("[in {d}]"));
            if background {
                detail += " (keeps running in the background)";
            }
            Ok(Call {
                request: ToolRequest {
                    kind: "execute".into(),
                    title: command.clone(),
                    detail,
                    ..ToolRequest::default()
                },
                job: if background {
                    Job::Start { command, directory }
                } else {
                    Job::Run {
                        command,
                        directory,
                        timeout: Duration::from_secs(seconds),
                    }
                },
            })
        }
        _ => Err(format!("unknown tool: {name}")),
    }
}

/// Cuts at a character boundary and says so.
pub fn cut(mut text: String) -> String {
    if let Some((end, _)) = text.char_indices().nth(LIMIT) {
        text.truncate(end);
        text.push_str("\n(cut off here)");
    }
    text
}

/// Part of a file as the model is shown it.
pub struct Part {
    pub text: String,
    pub content: String,
    /// The last line shown in full.
    pub last: usize,
}

pub fn read(path: &Path, offset: usize, limit: usize) -> Result<Part, String> {
    let content = current(path)?;
    let total = content.lines().count();
    let mut out = String::new();
    let mut next = None;
    // Counted in characters: in bytes, Korean text would get a third as far.
    let mut shown = 0;
    let (mut last, mut clipped) = (offset - 1, false);
    for (index, line) in content.lines().enumerate().skip(offset - 1) {
        if index + 1 >= offset.saturating_add(limit) || shown > LIMIT {
            next = Some(index + 1);
            break;
        }
        clipped |= line.chars().nth(LINE).is_some();
        if !clipped {
            last = index + 1;
        }
        let line: String = line.chars().take(LINE).collect();
        let line = format!("{}\t{line}\n", index + 1);
        shown += line.chars().count();
        out += &line;
    }
    if let Some(next) = next {
        out += &format!("({total} lines in all; continue with offset={next})\n");
    }
    Ok(Part {
        text: out,
        content,
        last,
    })
}

fn list(path: &Path) -> Result<String, String> {
    let mut names: Vec<String> = fs::read_dir(path)
        .map_err(|e| e.to_string())?
        .filter_map(Result::ok)
        .map(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            if entry.path().is_dir() {
                format!("{name}/")
            } else {
                name
            }
        })
        .collect();
    names.sort();
    Ok(cut(names.join("\n")))
}

/// Every file under `root` that is neither ignored by git nor hidden from the
/// model, with the name to show for it.
fn files<'a>(
    root: &Path,
    workspace: &'a Path,
    hidden: &'a dyn Fn(&Path) -> bool,
) -> impl Iterator<Item = (PathBuf, String)> + 'a {
    ignore::WalkBuilder::new(root)
        .hidden(false)
        .require_git(false)
        .sort_by_file_name(Ord::cmp)
        .filter_entry(|e| e.file_name() != ".git")
        .build()
        .filter_map(Result::ok)
        .filter(|e| e.file_type().is_some_and(|t| t.is_file()))
        .filter_map(move |entry| {
            let path = entry.into_path();
            let shown = path.strip_prefix(workspace).unwrap_or(&path);
            let name = shown.display().to_string();
            (!hidden(shown)).then_some((path, name))
        })
}

fn matcher(root: &Path, glob: &str) -> Result<ignore::overrides::Override, String> {
    let mut builder = ignore::overrides::OverrideBuilder::new(root);
    builder.add(glob).map_err(|e| e.to_string())?;
    builder.build().map_err(|e| e.to_string())
}

fn search(
    root: &Path,
    pattern: &Regex,
    glob: Option<&str>,
    workspace: &Path,
    hidden: &dyn Fn(&Path) -> bool,
) -> Result<String, String> {
    let glob = glob.map(|g| matcher(root, g)).transpose()?;
    let (mut out, mut found) = (String::new(), 0);
    for (path, name) in files(root, workspace, hidden) {
        if glob
            .as_ref()
            .is_some_and(|g| !g.matched(&path, false).is_whitelist())
        {
            continue;
        }
        let Ok(content) = current(&path) else {
            continue;
        };
        for (number, line) in content.lines().enumerate() {
            if !pattern.is_match(line) {
                continue;
            }
            found += 1;
            if found > MATCHES || out.chars().count() > LIMIT {
                out += "(more matches; narrow the search)\n";
                return Ok(out);
            }
            let line: String = line.chars().take(300).collect();
            out += &format!("{name}:{}: {line}\n", number + 1);
        }
    }
    if out.is_empty() {
        out = "no matches".into();
    }
    Ok(out)
}

fn find(
    root: &Path,
    glob: &str,
    workspace: &Path,
    hidden: &dyn Fn(&Path) -> bool,
) -> Result<String, String> {
    let glob = matcher(root, glob)?;
    let names: Vec<String> = files(root, workspace, hidden)
        .filter(|(path, _)| glob.matched(path, false).is_whitelist())
        .map(|(_, name)| name)
        .take(1000)
        .collect();
    if names.is_empty() {
        return Ok("no files".into());
    }
    Ok(cut(names.join("\n")))
}

/// Runs a command to its end, reporting to `watch` meanwhile.
pub fn run_command(
    command: &str,
    directory: &Path,
    timeout: Duration,
    interrupts: &AtomicUsize,
    watch: &mut verify::Watch,
) -> Result<String, String> {
    run_command_with(command, directory, timeout, interrupts, false, watch)
}

/// Runs a command, optionally auto-answering safe shell confirmation prompts
/// (and stopping on password/secret prompts) when `auto_confirm` is enabled.
pub fn run_command_with(
    command: &str,
    directory: &Path,
    timeout: Duration,
    interrupts: &AtomicUsize,
    auto_confirm: bool,
    watch: &mut verify::Watch,
) -> Result<String, String> {
    let ran = verify::run_watched_with(
        command,
        directory,
        interrupts,
        LIMIT,
        timeout,
        auto_confirm,
        watch,
    )
    .map_err(|e| e.to_string())?;
    let status = if ran.blocked_secret {
        "stopped: command prompted for a password or secret (not auto-answered in yolo mode)".into()
    } else if ran.timed_out {
        format!(
            "timed out after {}s and was stopped, with no output for the last {}s. If it \
             was waiting for input, use non-interactive options; run a server or watcher \
             in the background.",
            timeout.as_secs(),
            ran.quiet.as_secs()
        )
    } else if ran.interrupted {
        "interrupted by the user".into()
    } else {
        match ran.code {
            Some(code) => format!("exit status {code}"),
            None => "stopped by a signal".into(),
        }
    };
    Ok(format!("{status}\n{}", ran.output))
}

/// Does what was prepared. `hidden` says which workspace files searches must
/// not look into.
pub fn run(
    job: Job,
    workspace: &Path,
    hidden: &dyn Fn(&Path) -> bool,
    interrupts: &AtomicUsize,
) -> Result<String, String> {
    match job {
        Job::Read {
            path,
            offset,
            limit,
        } => read(&path, offset, limit).map(|part| part.text),
        Job::List(path) => list(&path),
        Job::Search {
            root,
            pattern,
            glob,
        } => search(&root, &pattern, glob.as_deref(), workspace, hidden),
        Job::Find { root, glob } => find(&root, &glob, workspace, hidden),
        Job::Write { path, content } => {
            let parent = path.parent().unwrap_or(workspace);
            fs::create_dir_all(parent)
                .and_then(|()| fs::write(&path, content))
                .map_err(|e| e.to_string())?;
            let shown = policy::relative(&path, workspace).unwrap_or(path);
            Ok(format!("wrote {}", shown.display()))
        }
        Job::Run {
            command,
            directory,
            timeout,
        } => run_command(&command, &directory, timeout, interrupts, &mut |_, _| {}),
        // These need the session, which keeps what they make.
        Job::Start { .. } | Job::Attach { .. } => Err("not run here".into()),
    }
}

fn tool(name: &str, description: &str, required: &[&str], properties: Value) -> Value {
    json!({
        "name": name,
        "description": description,
        "inputSchema": {"type": "object", "properties": properties, "required": required},
    })
}

/// The tools offered to the model. `files` adds gemini-rs's own file and
/// command tools, `delegate` the subagents.
pub fn definitions(files: bool, delegate: bool, hosted: bool) -> Vec<Value> {
    let path = json!({"type": "string", "description": "Relative to the workspace"});
    let word = json!({"type": "string"});
    let count = json!({"type": "integer"});
    let mut tools = Vec::new();
    if files {
        tools.extend([
            tool(
                "read",
                if hosted {
                    "Read a text file in the workspace with line numbers, or look at an \
                     image or PDF. Long files come in parts: pass offset (first line) \
                     and limit (number of lines) for the rest. For a file outside the \
                     workspace or a protected one, use read_outside instead."
                } else {
                    "Read a text file with line numbers, or look at an image or PDF. \
                     Long files come in parts: pass offset (first line) and limit \
                     (number of lines) for the rest."
                },
                &["path"],
                json!({"path": path, "offset": count, "limit": count}),
            ),
            tool(
                "list",
                "List one directory; names ending in / are directories.",
                &[],
                json!({"path": path}),
            ),
            tool(
                "search",
                "Search file contents with a regular expression, skipping what git \
                 ignores. Gives path:line: text. Narrow it with path or glob.",
                &["pattern"],
                json!({"pattern": word, "path": path, "glob": word}),
            ),
            tool(
                "find_files",
                "Find files by glob, such as *.rs or src/**/test_*.",
                &["pattern"],
                json!({"pattern": word, "path": path}),
            ),
            tool(
                "edit",
                "Replace an exact piece of a file. old_string must occur once, \
                 whitespace included, unless replace_all is set. Read the file first.",
                &["path", "old_string", "new_string"],
                json!({"path": path, "old_string": word, "new_string": word,
                       "replace_all": {"type": "boolean"}}),
            ),
            tool(
                "write",
                "Create a file or replace its whole content. A file that exists must have \
                 been read whole first. Prefer edit for changes.",
                &["path", "content"],
                json!({"path": path, "content": word}),
            ),
            tool(
                "run_command",
                "Run a shell command and get its exit status and output. It cannot \
                 be interactive. The default time limit is 120 seconds. For a server \
                 or other command that does not end, set background.",
                &["command"],
                json!({"command": word, "directory": path, "timeout_seconds": count,
                       "background": {"type": "boolean"}}),
            ),
            tool(
                "process_output",
                "Whether a background command still runs, and what it wrote since \
                 you last asked.",
                &["id"],
                json!({"id": count}),
            ),
            tool(
                "stop_process",
                "Stop a background command.",
                &["id"],
                json!({"id": count}),
            ),
        ]);
    }
    if files && hosted {
        tools.push(tool(
            "read_outside",
            "Read a file outside the workspace, or a protected one such as .env. \
             The user is asked first.",
            &["path"],
            json!({"path": word, "offset": count, "limit": count}),
        ));
    }
    tools.push(tool(
        "check",
        "Run the user's verification command (build or tests) and return whether \
         it passed and the end of its output. Call it after changing code.",
        &[],
        json!({}),
    ));
    if delegate {
        tools.push(tool(
            "delegate",
            "Hand up to 4 independent investigations to subagents that run in \
             parallel with fresh contexts. They can read and search but change \
             nothing, and return only findings. A subagent sees nothing of this \
             conversation, so each task must say all it needs.",
            &["tasks"],
            json!({"tasks": {"type": "array", "items": word, "minItems": 1, "maxItems": 4}}),
        ));
    }
    tools.push(tool(
        "plan",
        "Keep your list for work of more than a couple of steps: the user's \
         requirements and the steps with their status. It is repeated to you, so \
         that a long task loses nothing. Each list given replaces the earlier one.",
        &[],
        json!({"requirements": {"type": "array", "items": word},
               "steps": {"type": "array", "items": {"type": "object",
                   "properties": {"text": word,
                       "status": {"type": "string", "enum": ["todo", "doing", "done"]}},
                   "required": ["text", "status"]}}}),
    ));
    if delegate {
        tools.push(tool(
            "review",
            "Have a session that has not seen this conversation review the \
             uncommitted changes, and get its findings. Check each one before \
             acting on it.",
            &[],
            json!({"focus": word}),
        ));
    }
    tools
}
