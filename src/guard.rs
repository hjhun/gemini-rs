//! What keeps a careless call from costing the user their code.
use std::collections::HashMap;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::{Path, PathBuf};

/// What models put where they leave code out, as gemini-cli's own tools see it.
const LEFT_OUT: [&str; 7] = [
    "rest of",
    "rest of method",
    "rest of methods",
    "rest of code",
    "unchanged code",
    "unchanged method",
    "unchanged methods",
];

/// The shorthand a line is, if it is one.
fn placeholder(line: &str) -> Option<String> {
    let mut text = line.trim();
    for comment in ["//", "#"] {
        text = text.strip_prefix(comment).unwrap_or(text).trim();
    }
    if let Some(inside) = text.strip_prefix('(').and_then(|t| t.strip_suffix(')')) {
        text = inside.trim();
    }
    // gemini-cli lets "... rest of code ..." through, which models write too.
    text = text.trim_start_matches('.').trim_start();
    let (before, after) = text.split_once("...")?;
    let before = normal(&before.to_lowercase());
    let dots = after.trim().chars().all(|c| c == '.');
    (dots && LEFT_OUT.contains(&before.as_str())).then(|| line.trim().to_string())
}

/// The first line of `new` that stands for code left out, unless `old` had it.
pub fn left_out(old: &str, new: &str) -> Option<String> {
    let had: Vec<String> = old.lines().filter_map(placeholder).collect();
    new.lines()
        .filter_map(placeholder)
        .find(|line| !had.contains(line))
}

/// A line without the differences that whitespace makes.
fn normal(line: &str) -> String {
    line.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Most lines shown of what came close.
const CLOSE: usize = 40;

/// The lines of `content` most like `wanted`, numbered, when at least half of it
/// is there apart from whitespace.
pub fn close(content: &str, wanted: &str) -> Option<String> {
    let lines: Vec<&str> = content.lines().collect();
    let have: Vec<String> = lines.iter().map(|line| normal(line)).collect();
    let want: Vec<String> = wanted.lines().map(normal).collect();
    // Braces and blank lines are everywhere.
    let telling = |line: &str| line.len() > 2;
    let count = want.iter().filter(|line| telling(line)).count();
    let score = |at: usize| {
        want.iter()
            .zip(&have[at..])
            .filter(|(want, have)| telling(want) && want == have)
            .count()
    };
    let (best, at) = (0..have.len())
        .map(|at| (score(at), at))
        .max_by_key(|&(score, at)| (score, usize::MAX - at))?;
    if best == 0 || best * 2 < count {
        return None;
    }
    let end = (at + want.len().min(CLOSE)).min(lines.len());
    let mut shown = format!("lines {}-{end}:\n", at + 1);
    for (number, line) in (at + 1..).zip(&lines[at..end]) {
        shown += &format!("{number}\t{line}\n");
    }
    Some(shown)
}

fn digest(content: &str) -> u64 {
    let mut hasher = DefaultHasher::new();
    content.hash(&mut hasher);
    hasher.finish()
}

fn key(path: &Path) -> PathBuf {
    path.canonicalize().unwrap_or_else(|_| path.to_path_buf())
}

/// How much of each file, as it then was, the model has been shown.
#[derive(Default)]
pub struct Seen(HashMap<PathBuf, (u64, usize)>);

impl Seen {
    /// Lines `first` to `last` of `content` were shown.
    pub fn part(&mut self, path: &Path, content: &str, first: usize, last: usize) {
        let digest = digest(content);
        let entry = self.0.entry(key(path)).or_insert((digest, 0));
        if entry.0 != digest {
            *entry = (digest, 0);
        }
        // Only what follows on from the start counts.
        if first <= entry.1 + 1 {
            entry.1 = entry.1.max(last);
        }
    }

    /// The model wrote all of `content` itself, or knows the change to it.
    pub fn all(&mut self, path: &Path, content: &str) {
        let last = content.lines().count();
        self.0.insert(key(path), (digest(content), last));
    }

    /// Whether the model has seen the whole file as it is now.
    pub fn whole(&self, path: &Path, content: &str) -> bool {
        self.0
            .get(&key(path))
            .is_some_and(|&(seen, last)| seen == digest(content) && last >= content.lines().count())
    }
}
