//! What a reviewer that has not seen the conversation is asked.
use crate::snapshot;
use std::io;
use std::path::Path;

/// Largest diff handed to the reviewer.
const LIMIT: usize = 60_000;

pub struct Request {
    pub prompt: String,
    /// What the reviewer was not given, for whoever asked.
    pub notes: Vec<String>,
}

/// The request to review what is not committed; `None` if nothing is.
pub fn request(workspace: &Path, focus: Option<&str>) -> io::Result<Option<Request>> {
    let now = snapshot::take(workspace)?;
    let (mut diff, omitted) = snapshot::review_diff(workspace, &snapshot::head(workspace)?, &now)?;
    let mut notes = Vec::new();
    if !omitted.is_empty() {
        notes.push(format!("not sent for review: {}", omitted.join(", ")));
    }
    if diff.is_empty() {
        return Ok(None);
    }
    if let Some((end, _)) = diff.char_indices().nth(LIMIT) {
        diff.truncate(end);
        diff.push_str("\n(diff cut off here; read the files for the rest)\n");
        notes.push("the diff is long and was cut: only its start was sent".into());
    }
    let focus = focus.map_or(String::new(), |f| {
        format!("Pay particular attention to: {f}\n")
    });
    let prompt = format!(
        "Review the change below. You did not write it. Read the surrounding code \
         as needed; change nothing. Report only real defects: bugs, unhandled \
         failures, broken compatibility, missing tests. Give file and line and a \
         concrete failing case for each, most severe first. If there are none, say \
         so.\n{focus}\n```diff\n{diff}\n```"
    );
    Ok(Some(Request { prompt, notes }))
}
