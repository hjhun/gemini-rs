use similar::TextDiff;

pub const BOLD: &str = "\x1b[1m";
pub const DIM: &str = "\x1b[2m";
pub const RED: &str = "\x1b[31m";
pub const GREEN: &str = "\x1b[32m";
pub const CYAN: &str = "\x1b[36m";
pub const RESET: &str = "\x1b[0m";

/// A unified diff with three lines of context.
pub fn diff(old: &str, new: &str) -> String {
    TextDiff::from_lines(old, new)
        .unified_diff()
        .context_radius(3)
        .to_string()
}

/// Just enough Markdown for a terminal. In color, output is held back until a
/// line is complete; the input must already be free of control characters.
pub struct Markdown {
    color: bool,
    in_code: bool,
    pending: String,
}

impl Markdown {
    pub fn new(color: bool) -> Self {
        Self {
            color,
            in_code: false,
            pending: String::new(),
        }
    }

    pub fn push(&mut self, text: &str) -> String {
        if !self.color {
            return text.to_string();
        }
        self.pending.push_str(text);
        let mut out = String::new();
        while let Some(end) = self.pending.find('\n') {
            let line: String = self.pending.drain(..=end).collect();
            out += &self.line(&line[..end]);
            out.push('\n');
        }
        out
    }

    pub fn finish(&mut self) -> String {
        let rest = std::mem::take(&mut self.pending);
        if rest.is_empty() {
            return rest;
        }
        let out = self.line(&rest);
        self.in_code = false;
        out
    }

    fn line(&mut self, line: &str) -> String {
        if line.trim_start().starts_with("```") {
            self.in_code = !self.in_code;
            format!("{DIM}{line}{RESET}")
        } else if self.in_code {
            line.to_string()
        } else if line.starts_with('#') {
            format!("{BOLD}{line}{RESET}")
        } else {
            let code = wrap(line, "`", CYAN);
            wrap(&code, "**", BOLD)
        }
    }
}

/// Replaces each matched pair of `mark` with a style.
fn wrap(line: &str, mark: &str, style: &str) -> String {
    let parts: Vec<&str> = line.split(mark).collect();
    let mut out = parts[0].to_string();
    for (index, part) in parts.iter().enumerate().skip(1) {
        if index % 2 == 0 {
            out += part;
        } else if index + 1 < parts.len() {
            out += &format!("{style}{part}{RESET}");
        } else {
            out += mark;
            out += part;
        }
    }
    out
}
