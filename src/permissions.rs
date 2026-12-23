//! The user's and the project's own rules on top of the built-in policy.
//!
//! The user's file may both allow and deny commands. A file in the repository
//! may only deny: whoever can write to the repository must not be able to run
//! anything without the user being asked.
use crate::policy::{self, ToolRequest};
use serde_json::{Map, Value};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

/// The repository's own file.
pub const PROJECT_FILE: &str = ".gemini-rs.json";

#[derive(Debug, Clone, Default)]
pub struct Permissions {
    allow: Vec<String>,
    deny: Vec<String>,
    /// Set when the repository tried to allow something.
    pub ignored_allow: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    /// Run without asking, because of this pattern.
    Allow(String),
    Deny(String),
}

/// Where the user's file lives.
pub fn user_file() -> PathBuf {
    std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| {
            PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".config")
        })
        .join("gemini-rs/permissions.json")
}

fn invalid(file: &Path, what: &str) -> io::Error {
    io::Error::other(format!("{}: {what}", file.display()))
}

/// A JSON object with none but the known keys; a typo must not silently drop a
/// rule. A missing file is an empty object.
fn object(file: &Path, known: &[&str]) -> io::Result<Map<String, Value>> {
    let text = match fs::read_to_string(file) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Map::new()),
        result => result.map_err(|e| invalid(file, &e.to_string()))?,
    };
    let value: Value = serde_json::from_str(&text).map_err(|e| invalid(file, &e.to_string()))?;
    checked(file, value, known)
}

fn checked(file: &Path, value: Value, known: &[&str]) -> io::Result<Map<String, Value>> {
    let Value::Object(map) = value else {
        return Err(invalid(file, "expected an object"));
    };
    match map.keys().find(|k| !known.contains(&k.as_str())) {
        Some(key) => Err(invalid(file, &format!("unknown key {key:?}"))),
        None => Ok(map),
    }
}

fn patterns(file: &Path, map: &Map<String, Value>, key: &str) -> io::Result<Vec<String>> {
    let Some(value) = map.get(key) else {
        return Ok(Vec::new());
    };
    value
        .as_array()
        .and_then(|a| a.iter().map(|v| v.as_str().map(String::from)).collect())
        .ok_or_else(|| invalid(file, &format!("{key} must be a list of strings")))
}

/// `*` stands for any text; everything else is literal.
fn matches(pattern: &str, text: &str) -> bool {
    let mut parts = pattern.split('*');
    let first = parts.next().unwrap_or_default();
    let Some(mut rest) = text.strip_prefix(first) else {
        return false;
    };
    let mut parts: Vec<&str> = parts.collect();
    let Some(last) = parts.pop() else {
        return rest.is_empty();
    };
    for part in parts {
        match rest.find(part) {
            Some(at) => rest = &rest[at + part.len()..],
            None => return false,
        }
    }
    rest.ends_with(last)
}

/// A pattern's own text as a regular expression over its JSON form.
fn literal(text: &str) -> String {
    let json = Value::from(text).to_string();
    let mut regex = String::new();
    for c in json[1..json.len() - 1].chars() {
        if "\\^.*+?()[]{}|$".contains(c) {
            regex.push('\\');
        }
        regex.push(c);
    }
    regex
}

/// Whether the shell would run exactly the one command the line reads as.
fn single(line: &str) -> bool {
    !line.contains([
        ';', '&', '|', '<', '>', '`', '$', '(', ')', '\n', '\r', '\\',
    ])
}

impl Permissions {
    pub fn load(user: &Path, workspace: &Path) -> io::Result<Self> {
        let map = object(user, &["allow", "deny", "projects"])?;
        let mut allow = patterns(user, &map, "allow")?;
        let mut deny = patterns(user, &map, "deny")?;
        if let Some(projects) = map.get("projects") {
            let projects = projects
                .as_object()
                .ok_or_else(|| invalid(user, "projects must be an object"))?;
            for (path, rules) in projects {
                let rules = checked(user, rules.clone(), &["allow", "deny"])?;
                if Path::new(path) == workspace {
                    allow.extend(patterns(user, &rules, "allow")?);
                    deny.extend(patterns(user, &rules, "deny")?);
                }
            }
        }
        let file = workspace.join(PROJECT_FILE);
        let project = object(&file, &["allow", "deny"])?;
        deny.extend(patterns(&file, &project, "deny")?);
        Ok(Self {
            allow,
            deny,
            ignored_allow: project.contains_key("allow"),
        })
    }

    fn denied(&self, text: &str) -> Option<Verdict> {
        let pattern = self.deny.iter().find(|p| matches(p, text))?;
        Some(Verdict::Deny(format!("your rule {pattern:?}")))
    }

    /// Whether a rule keeps the model away from this workspace file.
    pub fn hides(&self, relative: &Path) -> bool {
        self.denied(&relative.to_string_lossy()).is_some()
    }

    /// The allow rules in gemini-cli's policy language, for its screen, which
    /// asks the user before a call reaches us. Like `judge`, a rule covers one
    /// command and no more; a command in another directory is still asked about.
    pub fn gemini_rules(&self, server: &str) -> String {
        // Anything the shell would take as more than one command is left out, and
        // so is the backslash, which in the JSON form only precedes a quote.
        // gemini-cli also refuses a quantified group that holds a quantifier, `(?:`
        // included, so what is optional is an empty alternative instead.
        const ANY: &str = r#"([^"\\;&|<>`$()]|\\")*"#;
        self.allow
            .iter()
            .filter(|pattern| single(pattern))
            .map(|pattern| {
                let body: Vec<String> = pattern.split('*').map(literal).collect();
                // The arguments as gemini-cli writes them: keys in order, each
                // between NULs.
                let regex = format!(
                    r#"^\{{(\x00"background":true\x00,|\x00"background":false\x00,|)\x00"command":"{}"\x00(,\x00"directory":"\."\x00|)(,\x00"timeout_seconds":[0-9]+\x00|)\}}$"#,
                    body.join(ANY)
                );
                format!(
                    "\n[[rule]]\nmcpName = \"{server}\"\ntoolName = \"run_command\"\n\
                     argsPattern = {}\ndecision = \"allow\"\npriority = 100\n\
                     modes = [\"default\", \"autoEdit\"]\n",
                    Value::from(regex)
                )
            })
            .collect()
    }

    /// `None` leaves the decision to the user.
    pub fn judge(&self, request: &ToolRequest, workspace: &Path) -> Option<Verdict> {
        match request.kind.as_str() {
            "execute" => {
                let line = request.title.as_str();
                if let Some(denied) = std::iter::once(line.to_string())
                    .chain(policy::simple_commands(line))
                    .find_map(|command| self.denied(&command))
                {
                    return Some(denied);
                }
                let here = policy::directory(&request.detail)
                    .is_none_or(|dir| policy::is_within(Path::new(dir), workspace));
                let pattern = self.allow.iter().find(|p| matches(p, line))?;
                (here && single(line)).then(|| Verdict::Allow(pattern.clone()))
            }
            "edit" | "delete" | "move" | "read" | "read_outside" => {
                request.paths.iter().find_map(|path| {
                    let relative = policy::relative(path, workspace)?;
                    self.denied(&relative.to_string_lossy())
                })
            }
            _ => None,
        }
    }
}
