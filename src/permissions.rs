//! The user's and the project's own rules on top of the built-in policy.
//!
//! The user's file may both allow and deny commands. A file in the repository
//! may only deny: whoever can write to the repository must not be able to run
//! anything without the user being asked.
use crate::policy::{self, ToolRequest};
use crate::sandbox::Settings;
use regex::Regex;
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
    /// Whether `DEFAULTS` apply.
    defaults: bool,
    /// How to sandbox commands, if the user wants that.
    pub sandbox: Option<Settings>,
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

/// Commands that only read, and so run unasked unless the user turns this off.
/// Each stands for itself and, with its second entry, for itself with arguments.
/// Building and testing are not here: they run whatever the workspace says to.
const DEFAULTS: [&str; 11] = [
    "git status",
    "git status *",
    "git diff",
    "git diff *",
    "git log",
    "git log *",
    "git show",
    "git show *",
    "ls",
    "ls *",
    "pwd",
];

/// What a command of `DEFAULTS` must not hold to run unasked: it writes a file of
/// the caller's choosing, runs a diff program, shows a secret, or goes outside
/// the workspace. Quoting and escapes could hide any of these.
const NOT_UNASKED: [&str; 7] = [
    "--output",
    r"\.env",
    r"\.ssh",
    "--no-index",
    "--ext-diff",
    "~",
    "'",
];

/// The same, where the command as written and in gemini-cli's JSON differ: a
/// quote, backslash or tab, an absolute path, and `..` as a part of a path.
const NOT_UNASKED_TYPED: [&str; 3] = [r#"["\\\t]"#, r"[ =]/", r"(^|[ =/])\.\.($|[ /])"];
/// In JSON all three of the first start with a backslash, and the command ends
/// with a quote.
const NOT_UNASKED_JSON: [&str; 3] = [r"\\", r"[ =]/", r#"[ =/]\.\.[ /"]"#];

/// Whether a command of `DEFAULTS` may run unasked.
fn harmless(line: &str) -> bool {
    !NOT_UNASKED
        .iter()
        .chain(&NOT_UNASKED_TYPED)
        .any(|mark| Regex::new(mark).is_ok_and(|mark| mark.is_match(line)))
}

/// Whether the shell would run exactly the one command the line reads as.
fn single(line: &str) -> bool {
    !line.contains([
        ';', '&', '|', '<', '>', '`', '$', '(', ')', '\n', '\r', '\\',
    ])
}

impl Permissions {
    pub fn load(user: &Path, workspace: &Path) -> io::Result<Self> {
        let map = object(user, &["allow", "deny", "projects", "defaults", "sandbox"])?;
        let defaults = match map.get("defaults") {
            None => true,
            Some(value) => value
                .as_bool()
                .ok_or_else(|| invalid(user, "defaults must be true or false"))?,
        };
        let sandbox = match map.get("sandbox") {
            None => None,
            Some(value) => Settings::from_json(value).map_err(|why| invalid(user, why))?,
        };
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
            defaults,
            sandbox,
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
        let defaults: &[&str] = if self.defaults { &DEFAULTS } else { &[] };
        // gemini-cli takes the rule with the highest priority: what the user
        // allows, then what must still be asked, then what we allow.
        let asked: String = if self.defaults {
            NOT_UNASKED
                .iter()
                .chain(&NOT_UNASKED_JSON)
                .map(|mark| {
                    let regex = format!(r#"\x00"command":"[^\x00]*{mark}"#);
                    format!(
                        "\n[[rule]]\nmcpName = \"{server}\"\ntoolName = \"run_command\"\n\
                         argsPattern = {}\ndecision = \"ask_user\"\npriority = 95\n\
                         modes = [\"default\", \"autoEdit\"]\n",
                        Value::from(regex)
                    )
                })
                .collect()
        } else {
            String::new()
        };
        let allowed: String = self
            .allow
            .iter()
            .map(|pattern| (pattern.as_str(), 100))
            .chain(defaults.iter().map(|pattern| (*pattern, 90)))
            .filter(|(pattern, _)| single(pattern))
            .map(|(pattern, priority)| {
                let body: Vec<String> = pattern.split('*').map(literal).collect();
                // The arguments as gemini-cli writes them: keys in order, each
                // between NULs.
                let regex = format!(
                    r#"^\{{(\x00"background":true\x00,|\x00"background":false\x00,|)\x00"command":"{}"\x00(,\x00"directory":"\."\x00|)(,\x00"timeout_seconds":[0-9]+\x00|)\}}$"#,
                    body.join(ANY)
                );
                format!(
                    "\n[[rule]]\nmcpName = \"{server}\"\ntoolName = \"run_command\"\n\
                     argsPattern = {}\ndecision = \"allow\"\npriority = {priority}\n\
                     modes = [\"default\", \"autoEdit\"]\n",
                    Value::from(regex)
                )
            })
            .collect();
        asked + &allowed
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
                let ours = || {
                    let defaults = self.defaults && harmless(line);
                    DEFAULTS
                        .iter()
                        .find(|p| defaults && matches(p, line))
                        .map(|p| (*p).to_string())
                };
                let pattern = self
                    .allow
                    .iter()
                    .find(|p| matches(p, line))
                    .cloned()
                    .or_else(ours)?;
                (here && single(line)).then_some(Verdict::Allow(pattern))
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
