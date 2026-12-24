//! The two lines under gemini-cli's input, painted over with bars for how full
//! the context is and how much of the day's quota is used. gemini-cli takes no
//! status line of anyone else's, so its output is followed on a screen of our
//! own and its footer is drawn again after each frame.
use crate::settings::{self, save};
use crate::thinking::Outcome;
use serde_json::{Map, Value, json};
use std::io;
use std::num::NonZeroU16;
use std::path::Path;
use unicode_width::UnicodeWidthChar;

/// What ends a frame: synchronized output, as tmux takes it too.
const ENDS: [&[u8]; 2] = [b"\x1b[?2026l", b"\x1bP=2s\x1b\\"];

const PLACE: &str = "38;2;232;197;160;1";
const MODEL: &str = "38;2;217;119;87;1";
const MUTED: &str = "38;2;140;130;121";
const FINE: &str = "38;2;217;119;87";
const HIGH: &str = "38;2;229;169;82";
const FULL: &str = "38;2;224;90;79";
const EMPTY: &str = "38;2;96;88;81";
/// From these percentages on a bar changes colour.
const WARN: u32 = 70;
const CRITICAL: u32 = 90;

/// What gemini-cli's footer says.
#[derive(Debug, Default, PartialEq, Eq)]
struct Footer {
    workspace: String,
    branch: String,
    model: String,
    context: Option<u32>,
    quota: Option<u32>,
    sandbox: String,
    /// Whatever else the user has asked gemini-cli to show.
    others: Vec<String>,
}

/// Runs of text on one row, with the columns they begin and end at. A single
/// space belongs to the text around it.
fn segments(screen: &vt100::Screen, row: u16) -> Vec<(u16, u16, String)> {
    let mut found: Vec<(u16, u16, String)> = Vec::new();
    for column in 0..screen.size().1.get() {
        let Some(cell) = screen.cell(row, column) else {
            continue;
        };
        if cell.is_wide_continuation() {
            if let Some(last) = found.last_mut() {
                last.1 = last.1.max(column);
            }
            continue;
        }
        let text = cell.contents();
        if text.trim().is_empty() {
            continue;
        }
        match found.last_mut() {
            Some((_, end, so_far)) if column <= *end + 2 => {
                if column == *end + 2 {
                    so_far.push(' ');
                }
                so_far.push_str(text);
                *end = column;
            }
            _ => found.push((column, column, text.to_string())),
        }
    }
    found
}

/// `34% used`, `34%` or `limit reached`.
fn percent(value: &str) -> Option<u32> {
    if value.eq_ignore_ascii_case("limit reached") {
        return Some(100);
    }
    value.split_once('%')?.0.trim().parse().ok()
}

/// The footer and the row of its labels, if it is the last thing on the screen.
fn find(screen: &vt100::Screen) -> Option<(u16, Footer)> {
    let values = (0..screen.size().0.get())
        .rev()
        .find(|row| !segments(screen, *row).is_empty())?;
    let row = values.checked_sub(1)?;
    let labels = segments(screen, row);
    let has = |name: &str| labels.iter().any(|(_, _, label)| label == name);
    if !has("/model") || !(has("context") || has("quota")) {
        return None;
    }
    let mut footer = Footer::default();
    for (start, end, value) in segments(screen, values) {
        let label = labels
            .iter()
            .find(|(from, to, _)| start <= *to && *from <= end)
            .map(|(_, _, label)| label.as_str());
        match label {
            Some("/model") => footer.model = value,
            Some("context") => footer.context = percent(&value),
            Some("quota") => footer.quota = percent(&value),
            Some("workspace (/directory)") => footer.workspace = value,
            Some("branch") => footer.branch = value,
            Some("sandbox") if value != "no sandbox" => footer.sandbox = value,
            Some("sandbox") => {}
            _ if value != "…" => footer.others.push(value),
            _ => {}
        }
    }
    Some((row, footer))
}

fn width(text: &str) -> usize {
    text.chars().filter_map(UnicodeWidthChar::width).sum()
}

/// A piece of a line and how it is coloured.
type Piece = (&'static str, String);

fn length(pieces: &[Piece]) -> usize {
    pieces.iter().map(|(_, text)| width(text)).sum()
}

/// The pieces as far as `limit` columns go.
fn line(pieces: &[Piece], limit: usize, colour: bool) -> String {
    let mut out = String::new();
    let mut used = 0;
    for (style, text) in pieces {
        let mut fits = String::new();
        for c in text.chars() {
            let wide = c.width().unwrap_or(0);
            if used + wide > limit {
                break;
            }
            used += wide;
            fits.push(c);
        }
        let whole = fits.len() == text.len();
        if colour && !style.is_empty() {
            out += &format!("\x1b[{style}m{fits}\x1b[0m");
        } else {
            out += &fits;
        }
        if !whole {
            break;
        }
    }
    out
}

/// The end of `path` that fits in `limit` columns.
fn shortened(path: &str, limit: usize) -> String {
    if width(path) <= limit {
        return path.to_string();
    }
    let mut kept = Vec::new();
    let mut used = 1;
    for c in path.chars().rev() {
        used += c.width().unwrap_or(0);
        if used > limit {
            break;
        }
        kept.push(c);
    }
    if kept.is_empty() {
        return String::new();
    }
    std::iter::once('…').chain(kept.into_iter().rev()).collect()
}

fn place(footer: &Footer, limit: usize) -> Vec<Piece> {
    let bar = (MUTED, " │ ".to_string());
    let mut rest = vec![(MODEL, footer.model.clone())];
    let kept = footer.others.iter().map(|text| (MUTED, text));
    let sandbox = Some(&footer.sandbox).filter(|s| !s.is_empty());
    for (style, text) in sandbox.map(|s| (HIGH, s)).into_iter().chain(kept) {
        rest.extend([bar.clone(), (style, text.clone())]);
    }
    let branch = if footer.branch.is_empty() {
        String::new()
    } else {
        format!("({})", footer.branch)
    };
    // The workspace gives way: the leading space and the separator are its too.
    let room = limit.saturating_sub(1 + width(&branch) + 1 + 3 + length(&rest));
    let workspace = shortened(&footer.workspace, room);
    let mut pieces = vec![("", " ".to_string())];
    if !(workspace.is_empty() && branch.is_empty()) {
        let gap = if workspace.is_empty() || branch.is_empty() {
            ""
        } else {
            " "
        };
        pieces.extend([
            (PLACE, workspace),
            ("", gap.to_string()),
            (MUTED, branch),
            bar,
        ]);
    }
    pieces.append(&mut rest);
    pieces
}

fn gauge(label: &str, percent: Option<u32>, cells: u32) -> Vec<Piece> {
    let Some(percent) = percent else {
        return vec![(MUTED, format!("{label} -"))];
    };
    let style = match percent {
        p if p >= CRITICAL => FULL,
        p if p >= WARN => HIGH,
        _ => FINE,
    };
    let mut pieces = vec![(MUTED, format!("{label} "))];
    if cells > 0 {
        let filled = ((percent.min(100) * cells + 50) / 100) as usize;
        pieces.extend([
            (style, "█".repeat(filled)),
            (EMPTY, "░".repeat(cells as usize - filled)),
            ("", " ".to_string()),
        ]);
    }
    pieces.push((style, format!("{percent}%")));
    pieces
}

/// The two lines, with the longest bars that fit in `limit` columns.
fn render(footer: &Footer, limit: usize, colour: bool) -> [String; 2] {
    let mut meters = Vec::new();
    for cells in [10, 5, 0] {
        meters = vec![("", " ".to_string())];
        meters.extend(gauge("ctx", footer.context, cells));
        meters.push((MUTED, " │ ".to_string()));
        meters.extend(gauge("day", footer.quota, cells));
        if length(&meters) <= limit {
            break;
        }
    }
    [
        line(&place(footer, limit), limit, colour),
        line(&meters, limit, colour),
    ]
}

/// What draws over the footer on `screen` and leaves the cursor as it was.
fn paint(screen: &vt100::Screen, colour: bool) -> Option<Vec<u8>> {
    let (row, footer) = find(screen)?;
    let (rows, columns) = (screen.size().0.get(), screen.size().1.get());
    let [first, second] = render(&footer, usize::from(columns).saturating_sub(1), colour);
    let (cursor_row, cursor_column) = screen.cursor_position();
    // Moves relative to the cursor: the terminal may have scrolled further than
    // our screen has. A move of 0 rows would move one.
    let step = |from: u16, to: u16| match to.cmp(&from) {
        std::cmp::Ordering::Less => format!("\x1b[{}A", from - to),
        std::cmp::Ordering::Greater => format!("\x1b[{}B", to - from),
        std::cmp::Ordering::Equal => String::new(),
    };
    debug_assert!(row + 1 < rows);
    let mut out = format!(
        "\x1b[0m{}\r\x1b[2K{first}\x1b[1B\r\x1b[2K{second}{}\x1b[{}G",
        step(cursor_row, row),
        step(row + 1, cursor_row),
        cursor_column.min(columns.saturating_sub(1)) + 1,
    )
    .into_bytes();
    out.extend(screen.attributes_formatted().into_bytes());
    Some(out)
}

/// How many bytes at the end of `bytes` could be the start of an end of frame.
fn begun(bytes: &[u8]) -> usize {
    let longest = ENDS.iter().map(|end| end.len()).max().unwrap_or(0);
    (1..longest.min(bytes.len() + 1))
        .rev()
        .find(|n| {
            let tail = &bytes[bytes.len() - n..];
            ENDS.iter()
                .any(|end| end.len() > *n && end.starts_with(tail))
        })
        .unwrap_or(0)
}

/// A terminal that says it has no rows or columns gets one.
fn size(rows: u16, columns: u16) -> (NonZeroU16, NonZeroU16) {
    let one = |n| NonZeroU16::new(n).unwrap_or(NonZeroU16::MIN);
    (one(rows), one(columns))
}

/// Passes gemini-cli's output on, with its footer painted over.
pub struct Overlay {
    screen: vt100::Parser,
    held: Vec<u8>,
    colour: bool,
}

impl Overlay {
    pub fn new(rows: u16, columns: u16, colour: bool) -> Self {
        Self {
            screen: {
                let (rows, columns) = size(rows, columns);
                vt100::Parser::new(rows, columns, 0)
            },
            held: Vec::new(),
            colour,
        }
    }

    pub fn resize(&mut self, rows: u16, columns: u16) {
        let (rows, columns) = size(rows, columns);
        self.screen.screen_mut().set_size(rows, columns);
    }

    /// What the terminal is to get for `chunk`. Each frame is painted over just
    /// before it ends, so that the terminal shows it in one go.
    pub fn pass(&mut self, chunk: &[u8]) -> Vec<u8> {
        let mut bytes = std::mem::take(&mut self.held);
        bytes.extend_from_slice(chunk);
        let mut out = Vec::with_capacity(bytes.len());
        let mut rest = &bytes[..];
        while let Some((at, end)) = ENDS
            .iter()
            .filter_map(|end| {
                let at = rest.windows(end.len()).position(|w| w == *end)?;
                Some((at, end.len()))
            })
            .min()
        {
            self.screen.process(&rest[..at]);
            out.extend_from_slice(&rest[..at]);
            out.extend(paint(self.screen.screen(), self.colour).unwrap_or_default());
            self.screen.process(&rest[at..at + end]);
            out.extend_from_slice(&rest[at..at + end]);
            rest = &rest[at + end..];
        }
        let (now, later) = rest.split_at(rest.len() - begun(rest));
        self.screen.process(now);
        out.extend_from_slice(now);
        self.held = later.to_vec();
        out
    }

    /// What was held back, once nothing more comes.
    pub fn flush(&mut self) -> Vec<u8> {
        let held = std::mem::take(&mut self.held);
        self.screen.process(&held);
        held
    }
}

/// What the footer needs to show for there to be bars, the ones a narrow
/// terminal must keep first.
const ITEMS: [&str; 6] = [
    "model-name",
    "context-used",
    "quota",
    "workspace",
    "git-branch",
    "sandbox",
];

/// Has gemini-cli's footer show the context and the quota, the first time
/// gemini-rs draws over it, unless the user has set the footer up. Never again
/// after that.
pub fn first_run(home: &Path, state: &Path) -> io::Result<Outcome> {
    let record = state.join("statusline.json");
    if record.exists() || !home.join(".gemini").is_dir() {
        return Ok(Outcome::Nothing);
    }
    let remember = || {
        std::fs::create_dir_all(state)?;
        std::fs::write(&record, "{}")
    };
    let Some(mut settings) = settings::read(home)? else {
        remember()?;
        let snippet = json!({"ui": {"footer": {"items": ITEMS}}});
        return Ok(Outcome::Manual(serde_json::to_string_pretty(&snippet)?));
    };
    let ui = settings
        .entry("ui")
        .or_insert_with(|| Value::Object(Map::new()))
        .as_object_mut()
        .ok_or_else(|| io::Error::other("ui in settings.json is not what gemini-cli reads"))?;
    if ui.contains_key("footer") {
        remember()?;
        return Ok(Outcome::Nothing);
    }
    ui.insert("footer".into(), json!({"items": ITEMS}));
    save(home, settings)?;
    remember()?;
    Ok(Outcome::Added)
}
