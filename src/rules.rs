use std::fs;
use std::io;
use std::path::{Path, PathBuf};

/// Most of an instruction file that is worth sending.
const LIMIT: usize = 32 * 1024;

/// gemini-cli reads `GEMINI.md` itself but not `AGENTS.md`.
fn agents_md(workspace: &Path) -> Option<String> {
    if workspace.join("GEMINI.md").exists() {
        return None;
    }
    // A link could point at any file of the user's, which would then be sent.
    let path = workspace.join("AGENTS.md").canonicalize().ok()?;
    if !path.starts_with(workspace.canonicalize().ok()?) {
        return None;
    }
    let mut text = fs::read_to_string(path).ok()?;
    let mut end = text.len().min(LIMIT);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text.truncate(end);
    Some(text)
}

/// Sent ahead of the first prompt of a session.
pub fn preamble(workspace: &Path) -> String {
    let mut text = include_str!("rules.md").to_string();
    if let Some(instructions) = agents_md(workspace) {
        text += "\n";
        text += &repository(&instructions);
    }
    text
}

fn repository(instructions: &str) -> String {
    format!("# Repository instructions (AGENTS.md)\n\n{instructions}\n")
}

const BEGIN: &str = "<!-- gemini-rs:begin -->";
const END: &str = "<!-- gemini-rs:end -->";

/// The home directory gemini-cli keeps its `.gemini` in.
pub fn home() -> PathBuf {
    std::env::var_os("GEMINI_CLI_HOME")
        .filter(|v| !v.is_empty())
        .or_else(|| std::env::var_os("HOME"))
        .unwrap_or_default()
        .into()
}

/// The only file gemini-cli takes into its system instruction.
fn memory(home: &Path) -> PathBuf {
    home.join(".gemini/GEMINI.md")
}

fn read_memory(home: &Path) -> io::Result<String> {
    match fs::read_to_string(memory(home)) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(String::new()),
        result => result,
    }
}

/// The user's text with our block taken out. A block that was half removed by
/// hand is an error: there is no telling which text is whose.
fn without_block(text: &str) -> io::Result<String> {
    match (text.find(BEGIN), text.find(END)) {
        (None, None) => Ok(text.to_string()),
        (Some(begin), Some(end)) if begin < end => {
            let rest = &text[end + END.len()..];
            let rest = rest.strip_prefix('\n').unwrap_or(rest);
            Ok(format!("{}{rest}", &text[..begin]))
        }
        _ => Err(io::Error::other(
            "the gemini-rs block in GEMINI.md is damaged; fix it by hand",
        )),
    }
}

pub fn installed(home: &Path) -> bool {
    read_memory(home).is_ok_and(|t| t.contains(BEGIN) && t.contains(END))
}

/// Puts the working rules where they become part of the system instruction.
/// Plain `gemini` reads them from there as well.
pub fn install(home: &Path) -> io::Result<PathBuf> {
    let mut text = without_block(&read_memory(home)?)?;
    if !text.is_empty() && !text.ends_with('\n') {
        text.push('\n');
    }
    text += &format!("{BEGIN}\n{}{END}\n", include_str!("rules.md"));
    let file = memory(home);
    fs::create_dir_all(home.join(".gemini"))?;
    fs::write(&file, text)?;
    Ok(file)
}

pub fn remove(home: &Path) -> io::Result<PathBuf> {
    let text = without_block(&read_memory(home)?)?;
    let file = memory(home);
    if file.exists() {
        fs::write(&file, text)?;
    }
    Ok(file)
}

/// The system prompt for a session that uses gemini-rs's tools.
pub fn system_prompt(workspace: &Path, home: &Path, rules: bool) -> String {
    let mut text = include_str!("system.md").to_string();
    if rules {
        // Installed rules arrive with gemini-cli's memory.
        if let Some(rules) = guidance(workspace, home) {
            text += "\n";
            text += &rules;
        }
    }
    text
}

/// What a session still has to be told with its first prompt.
pub fn guidance(workspace: &Path, home: &Path) -> Option<String> {
    if !installed(home) {
        return Some(preamble(workspace));
    }
    agents_md(workspace).map(|text| repository(&text))
}

/// A check command this kind of project usually has, only ever suggested.
pub fn suggested_check(workspace: &Path) -> Option<&'static str> {
    [
        ("Cargo.toml", "cargo test"),
        ("package.json", "npm test"),
        ("Makefile", "make"),
    ]
    .into_iter()
    .find_map(|(file, command)| workspace.join(file).exists().then_some(command))
}
