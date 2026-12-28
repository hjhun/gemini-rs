//! The turns of a session on gemini-cli's screen. gemini-cli's hooks tell when
//! one begins and ends; the files before and after are kept, so that the user
//! can look at a turn and undo it from outside the session.
use crate::snapshot::{self, Snapshot};
use crate::ui::sanitize;
use serde_json::{Map, Value, json};
use std::fs;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread;
use std::time::Duration;

/// What our slash commands send instead of a prompt, before the verb.
const COMMAND: &str = "gemini-rs:";
/// The slash commands, and what gemini-cli says of them.
pub const COMMANDS: [(&str, &str); 2] = [
    ("diff", "gemini-rs: what the last turn changed"),
    ("undo", "gemini-rs: put back what the last turn changed"),
];
/// Longest diff answered in the session.
const SHOWN: usize = 200;

/// The text a slash command of ours sends.
pub fn prompt_of(verb: &str) -> String {
    format!("{COMMAND}{verb}")
}

/// The verb, if a prompt is one of our slash commands.
pub fn command(prompt: &str) -> Option<&'static str> {
    let sent = prompt.trim().strip_prefix(COMMAND)?;
    COMMANDS
        .iter()
        .find(|(verb, _)| *verb == sent)
        .map(|(verb, _)| *verb)
}

/// Turns kept per workspace.
const KEPT: usize = 20;
/// How often the transcript is looked at while a call runs.
const WATCH: Duration = Duration::from_millis(100);

/// What the files were before a turn that changed them, and after it.
pub struct Change {
    pub id: u64,
    pub before: Snapshot,
    pub after: Snapshot,
}

/// The record of one workspace: its latest turns, and what the model has yet to
/// be told about them.
pub struct Journal<'a> {
    pub dir: &'a Path,
    pub workspace: &'a Path,
}

impl Journal<'_> {
    fn file(&self) -> std::path::PathBuf {
        self.dir.join("turns.json")
    }

    fn all(&self) -> Map<String, Value> {
        fs::read(self.file())
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default()
    }

    fn entry(&self) -> Value {
        let key = self.workspace.display().to_string();
        self.all().remove(&key).unwrap_or(Value::Null)
    }

    fn save(&self, turns: Vec<Value>, note: Value) -> io::Result<()> {
        let mut all = self.all();
        all.insert(
            self.workspace.display().to_string(),
            json!({"turns": turns, "note": note}),
        );
        fs::create_dir_all(self.dir)?;
        let temporary = self.dir.join(format!("turns.json.{}", std::process::id()));
        fs::write(&temporary, Value::Object(all).to_string())?;
        fs::rename(temporary, self.file())
    }

    fn turns(entry: &Value) -> Vec<Value> {
        entry["turns"].as_array().cloned().unwrap_or_default()
    }

    /// Adds the turn, or brings its record up to date.
    pub fn record(&self, change: &Change) -> io::Result<()> {
        let entry = self.entry();
        let mut turns = Self::turns(&entry);
        turns.retain(|turn| turn["id"] != change.id);
        turns.push(json!({"id": change.id, "before": change.before.to_json(),
                          "after": change.after.to_json()}));
        turns.drain(..turns.len().saturating_sub(KEPT));
        self.save(turns, entry["note"].clone())
    }

    /// The latest turn that changed something.
    pub fn last(&self) -> Option<Change> {
        let turn = Self::turns(&self.entry()).pop()?;
        Some(Change {
            id: turn["id"].as_u64()?,
            before: Snapshot::from_json(&turn["before"])?,
            after: Snapshot::from_json(&turn["after"])?,
        })
    }

    /// What the latest turn changed; `None` if no turn is on record.
    pub fn diff_last(&self) -> io::Result<Option<String>> {
        self.last()
            .map(|change| snapshot::diff(self.workspace, &change.before, &change.after))
            .transpose()
    }

    /// Puts back the latest turn, leaving the model a note about it. Returns
    /// the files touched; `None` if no turn is on record.
    pub fn undo_last(&self) -> io::Result<Option<String>> {
        let Some(change) = self.last() else {
            return Ok(None);
        };
        let files = snapshot::restore(self.workspace, &change.before, &change.after)?.join(", ");
        let mut turns = Self::turns(&self.entry());
        turns.pop();
        let note = format!("The user reverted your last changes to: {files}");
        self.save(turns, note.into())?;
        Ok(Some(files))
    }

    /// The answer to one of our slash commands.
    pub fn answer(&self, verb: &str) -> String {
        let result = match verb {
            "undo" => self
                .undo_last()
                .map(|files| files.map(|files| format!("restored: {files}"))),
            _ => self.diff_last().map(|diff| {
                diff.map(|diff| {
                    let mut lines: Vec<&str> = diff.lines().take(SHOWN + 1).collect();
                    if lines.len() > SHOWN {
                        lines[SHOWN] = "... (more: run gemini-rs diff)";
                    }
                    lines.join("\n")
                })
            }),
        };
        sanitize(&match result {
            Ok(Some(text)) => text,
            Ok(None) => format!("nothing to {verb} here (needs a git workspace)"),
            Err(e) => e.to_string(),
        })
    }

    /// The note for the model, which is then spent.
    pub fn take_note(&self) -> Option<String> {
        let entry = self.entry();
        let note = entry["note"].as_str()?.to_string();
        // Failing to forget it only means the model hears it twice.
        let _ = self.save(Self::turns(&entry), Value::Null);
        Some(note)
    }
}

/// Whether the transcript gained gemini-cli's note of a cancelled turn after
/// byte `from`. gemini-cli sends tools no word of it.
pub(crate) fn cancelled(transcript: &Path, from: u64) -> bool {
    let mut added = Vec::new();
    let read = fs::File::open(transcript).and_then(|mut file| {
        file.seek(SeekFrom::Start(from))?;
        file.read_to_end(&mut added)
    });
    read.is_ok()
        && String::from_utf8_lossy(&added).lines().any(|line| {
            serde_json::from_str::<Value>(line).is_ok_and(|record| {
                record["type"] == "info" && record["content"] == "Request cancelled."
            })
        })
}

/// Ends the watch, however the work does.
struct Done<'a>(&'a AtomicBool);

impl Drop for Done<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

/// Does `work`, and counts an interrupt into `interrupts` if the user cancels
/// the turn in gemini-cli meanwhile.
pub fn while_watching<T>(
    transcript: Option<&Path>,
    interrupts: &AtomicUsize,
    work: impl FnOnce() -> T,
) -> T {
    let Some(transcript) = transcript else {
        return work();
    };
    let from = fs::metadata(transcript).map_or(0, |m| m.len());
    let done = AtomicBool::new(false);
    thread::scope(|scope| {
        scope.spawn(|| {
            while !done.load(Ordering::SeqCst) {
                if cancelled(transcript, from) {
                    interrupts.fetch_add(1, Ordering::SeqCst);
                    break;
                }
                thread::sleep(WATCH);
            }
        });
        let _done = Done(&done);
        work()
    })
}
