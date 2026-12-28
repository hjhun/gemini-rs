//! The two lines under gemini-cli's input, painted over with bars for how full
//! the context is and how much of the day's quota is used. gemini-cli takes no
//! status line of anyone else's, so its output is followed on a screen of our
//! own and its footer is drawn again after each frame.
use crate::relay::Watch;
use crate::settings::{self, save};
use crate::thinking::Outcome;
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;
use std::io;
use std::num::NonZeroU16;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};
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
    /// Not in gemini-cli's footer: how hard the model thinks, and the time to
    /// the quota's reset.
    effort: Option<String>,
    reset: Option<String>,
    /// Seconds the current turn has been quiet past the stall threshold.
    stalled: Option<u64>,
    /// Seconds the current turn has been quietly thinking before stalling.
    thinking_secs: Option<u64>,
}

/// How the lines look and what they say beyond gemini-cli's footer.
#[derive(Debug, Default, Clone)]
pub struct Look {
    pub colour: bool,
    /// A model and how hard it thinks.
    pub effort: Option<(String, String)>,
    /// Where the reset times seen on the screen are kept.
    pub resets: Option<PathBuf>,
    /// Shared stall counter (seconds quiet, 0 when not stalled).
    pub stall: Option<Arc<AtomicU64>>,
    /// Shared watchdog state for screen progress and thinking indicators.
    pub watch: Option<Arc<Watch>>,
}

/// When a quota resets, as learned from a line of gemini-cli's screen.
struct Reset {
    at: u64,
    /// The line, so that one that stays on the screen is read once.
    text: String,
}

const DAY: u64 = 24 * 60 * 60;

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// `5h 30m`, up to where something else follows.
fn duration(text: &str) -> Option<u64> {
    let mut seconds = 0;
    let text = text.split([')', '│']).next().unwrap_or_default();
    for word in text.split_whitespace() {
        let word = word.trim_end_matches(['.', ',']);
        let (digits, unit) = word.split_at(word.len().saturating_sub(1));
        let unit = match unit {
            "h" => 3600,
            "m" => 60,
            _ => break,
        };
        let Ok(n) = digits.parse::<u64>() else {
            break;
        };
        seconds += n.min(DAY) * unit;
    }
    (seconds > 0).then_some(seconds)
}

/// `9h 5m`, a started minute counting as one.
fn spelled(seconds: u64) -> String {
    let minutes = seconds.div_ceil(60);
    match (minutes / 60, minutes % 60) {
        (0, m) => format!("{m}m"),
        (h, 0) => format!("{h}h"),
        (h, m) => format!("{h}h {m}m"),
    }
}

/// The names gemini-cli's quota table has for `model`.
fn tier(model: &str) -> String {
    let model = model.to_ascii_lowercase();
    ["flash-lite", "flash", "pro"]
        .iter()
        .find(|tier| model.contains(*tier))
        .map_or(model.clone(), |tier| tier.replace('-', " "))
}

/// The time to the reset of `model`'s quota. Past the time seen, it has come
/// around daily since.
fn until(resets: &BTreeMap<String, Reset>, model: &str) -> Option<String> {
    let now = now();
    let left = |reset: &Reset| {
        if reset.at > now {
            reset.at - now
        } else {
            DAY - (now - reset.at) % DAY
        }
    };
    let found = if model.to_ascii_lowercase().starts_with("auto") {
        // gemini-cli pools pro and flash, and takes the later of their resets.
        resets.values().map(left).max()
    } else {
        resets.get(&tier(model)).map(left)
    };
    found.map(spelled)
}

/// What the screen says about resets: rows of the quota table in `/model`, and
/// the line `/stats model` has for the model in use.
fn sightings(screen: &vt100::Screen) -> Vec<(String, u64, String)> {
    let columns = screen.size().1.get();
    let mut found = Vec::new();
    let mut current = None;
    for line in screen.rows(0, columns) {
        let line = line.trim_matches(|c: char| c.is_whitespace() || c == '│');
        if let Some((before, after)) = line.split_once("Resets:")
            && let Some((name, _)) = before.split_once('▬')
            && let Some(left) = after.split_once('(').and_then(|(_, d)| duration(d))
        {
            found.push((tier(name.trim()), left, line.to_string()));
        }
        let pooled = ["% used (Limit resets in ", "Limit reached, resets in "]
            .iter()
            .find_map(|mark| line.split_once(mark));
        if let Some(left) = pooled.and_then(|(_, d)| duration(d)) {
            current.get_or_insert((left, line.to_string()));
        }
    }
    if let Some((left, text)) = current
        && let Some((_, footer)) = find(screen)
    {
        found.push((tier(&footer.model), left, text));
    }
    found
}

fn load(file: &Path) -> BTreeMap<String, Reset> {
    let kept: Option<Map<String, Value>> = std::fs::read(file)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok());
    kept.into_iter()
        .flatten()
        .filter_map(|(name, value)| {
            let at = value["at"].as_u64()?;
            let text = value["text"].as_str()?.to_string();
            Some((name, Reset { at, text }))
        })
        .collect()
}

fn keep(file: &Path, resets: &BTreeMap<String, Reset>) -> io::Result<()> {
    let kept: Map<String, Value> = resets
        .iter()
        .map(|(name, r)| (name.clone(), json!({"at": r.at, "text": r.text})))
        .collect();
    if let Some(dir) = file.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(file, Value::Object(kept).to_string())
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
    if let Some(effort) = &footer.effort {
        rest.push((MUTED, format!(" ({effort})")));
    }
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
        if let Some(reset) = &footer.reset {
            meters.push((MUTED, format!(" ({reset})")));
        }
        if let Some(secs) = footer.stalled {
            let style = if secs >= 180 { FULL } else { HIGH };
            meters.push((MUTED, " │ ".to_string()));
            meters.push((style, format!("stalled {secs}s (Esc)")));
        } else if let Some(secs) = footer.thinking_secs {
            meters.push((MUTED, " │ ".to_string()));
            meters.push((MUTED, format!("thinking {secs}s")));
        }
        if length(&meters) <= limit {
            break;
        }
    }
    [
        line(&place(footer, limit), limit, colour),
        line(&meters, limit, colour),
    ]
}

/// gemini-cli's sign that its system prompt was replaced, which ours does.
const FACE: &str = "|\u{2310}\u{25a0}_\u{25a0}|";
const STAR: &str = "✦ ";
const NAME: &str = "gemini-rs";

/// The row of the sign closest above `below`, standing by itself, and the column
/// our name goes to in its place: ending where it did, or else beginning there.
fn face(screen: &vt100::Screen, below: u16) -> Option<(u16, u16, u16)> {
    let (row, start, end) = (0..below).rev().find_map(|row| {
        let found = segments(screen, row)
            .into_iter()
            .find(|(_, _, text)| text == FACE)?;
        Some((row, found.0, found.1))
    })?;
    let ours = (width(STAR) + width(NAME)) as u16;
    let free = |from: u16| {
        (from..from + ours).all(|column| {
            (start..=end).contains(&column)
                || screen
                    .cell(row, column)
                    .is_some_and(|cell| cell.contents().trim().is_empty())
        })
    };
    let at = (end + 1)
        .checked_sub(ours)
        .into_iter()
        .chain([start])
        .find(|at| free(*at))?;
    Some((row, start.min(at), at))
}

/// What draws over the footer on `screen` and leaves the cursor as it was.
fn paint(screen: &vt100::Screen, look: &Look, resets: &BTreeMap<String, Reset>) -> Option<Vec<u8>> {
    let (row, mut footer) = find(screen)?;
    footer.effort = look
        .effort
        .as_ref()
        .filter(|(model, _)| *model == footer.model)
        .map(|(_, effort)| effort.clone());
    footer.reset = until(resets, &footer.model);
    footer.stalled = look
        .stall
        .as_ref()
        .or_else(|| look.watch.as_ref().map(|w| &w.stalled))
        .map(|s| s.load(Ordering::Relaxed))
        .filter(|&s| s > 0);
    footer.thinking_secs = look
        .watch
        .as_ref()
        .map(|w| w.thinking_secs.load(Ordering::Relaxed))
        .filter(|&s| s > 0);
    let (rows, columns) = (screen.size().0.get(), screen.size().1.get());
    let [first, second] = render(&footer, usize::from(columns).saturating_sub(1), look.colour);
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
        "\x1b[0m{}\r\x1b[2K{first}\x1b[1B\r\x1b[2K{second}",
        step(cursor_row, row),
    );
    let mut at_row = row + 1;
    if let Some((row, from, at)) = face(screen, row) {
        let name = line(
            &[(MODEL, STAR.to_string()), (MUTED, NAME.to_string())],
            usize::from(columns),
            look.colour,
        );
        // Blanks over what of the sign our name does not cover.
        out += &format!(
            "{}\x1b[{}G{}{name}",
            step(at_row, row),
            from + 1,
            " ".repeat(usize::from(at - from)),
        );
        at_row = row;
    }
    out += &format!(
        "{}\x1b[{}G",
        step(at_row, cursor_row),
        cursor_column.min(columns.saturating_sub(1)) + 1,
    );
    let mut out = out.into_bytes();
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

/// Whether `ch` is a spinner glyph used by CLI progress indicators.
fn is_spinner(ch: char) -> bool {
    matches!(
        ch,
        '\u{2800}'..='\u{28ff}' | '◐' | '◓' | '◑' | '◒' | '◴' | '◷' | '◶' | '◵'
    )
}

/// Normalizes a visible screen row for progress hashing, stripping volatile
/// spinner glyphs and `(esc to cancel, 42s)` elapsed-time suffixes. Returns
/// `(normalized_text, is_thinking_line)`.
fn normalize_row(raw: &str) -> (String, bool) {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return (String::new(), false);
    }
    let lower = trimmed.to_ascii_lowercase();
    let has_esc_cancel = lower.contains("esc to cancel");
    let first = trimmed.chars().next();
    let spinner_prefix = first.is_some_and(is_spinner);
    let thinking_word =
        lower.contains("thinking") || lower.contains("reasoning") || lower.contains("waiting for");
    let is_thinking = has_esc_cancel || (spinner_prefix && thinking_word);
    if !is_thinking && !spinner_prefix {
        return (trimmed.to_string(), false);
    }
    let mut text = trimmed;
    if let Some(ch) = text.chars().next()
        && is_spinner(ch)
    {
        text = text[ch.len_utf8()..].trim_start();
    }
    if let Some(at) = text.to_ascii_lowercase().find("(esc to cancel") {
        text = text[..at].trim_end();
    }
    (text.to_string(), is_thinking)
}

/// Computes a content hash of the non-footer screen area (ignoring volatile
/// spinner animations and elapsed-time counters) and whether a thinking
/// indicator is currently visible.
fn screen_snapshot(screen: &vt100::Screen) -> (u64, bool) {
    let (rows, cols) = (screen.size().0.get(), screen.size().1.get());
    let body_rows = find(screen)
        .map(|(row, _)| row)
        .unwrap_or_else(|| rows.saturating_sub(2));
    let mut hash: u64 = 0xcbf29ce484222325;
    let mut thinking = false;
    let mut row_buf = String::with_capacity(usize::from(cols));
    for row in 0..body_rows {
        row_buf.clear();
        for col in 0..cols {
            if let Some(cell) = screen.cell(row, col) {
                row_buf.push_str(cell.contents());
            }
        }
        let (norm, row_thinking) = normalize_row(&row_buf);
        thinking |= row_thinking;
        for byte in norm.as_bytes() {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(0x100000001b3);
        }
        hash ^= 0xff;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    (hash, thinking)
}

/// Passes gemini-cli's output on, with its footer painted over.
pub struct Overlay {
    screen: vt100::Parser,
    held: Vec<u8>,
    look: Look,
    resets: BTreeMap<String, Reset>,
    last_stalled: u64,
    last_thinking_secs: u64,
    last_screen_hash: Option<u64>,
}

impl Overlay {
    pub fn new(rows: u16, columns: u16, look: Look) -> Self {
        Self {
            screen: {
                let (rows, columns) = size(rows, columns);
                vt100::Parser::new(rows, columns, 0)
            },
            held: Vec::new(),
            resets: look.resets.as_deref().map(load).unwrap_or_default(),
            look,
            last_stalled: 0,
            last_thinking_secs: 0,
            last_screen_hash: None,
        }
    }

    pub fn resize(&mut self, rows: u16, columns: u16) {
        let (rows, columns) = size(rows, columns);
        self.screen.screen_mut().set_size(rows, columns);
    }

    fn current_timers(&self) -> (u64, u64) {
        let stalled = self
            .look
            .stall
            .as_ref()
            .or_else(|| self.look.watch.as_ref().map(|w| &w.stalled))
            .map_or(0, |s| s.load(Ordering::Relaxed));
        let thinking = self
            .look
            .watch
            .as_ref()
            .map_or(0, |w| w.thinking_secs.load(Ordering::Relaxed));
        (stalled, thinking)
    }

    fn observe_screen(&mut self) {
        let Some(watch) = &self.look.watch else {
            return;
        };
        let (hash, thinking) = screen_snapshot(self.screen.screen());
        watch.thinking.store(thinking, Ordering::Relaxed);
        if let Some(prev) = self.last_screen_hash
            && prev != hash
        {
            watch.screen_progress.fetch_add(1, Ordering::Relaxed);
        }
        self.last_screen_hash = Some(hash);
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
            self.learn();
            self.observe_screen();
            (self.last_stalled, self.last_thinking_secs) = self.current_timers();
            out.extend(paint(self.screen.screen(), &self.look, &self.resets).unwrap_or_default());
            self.screen.process(&rest[at..at + end]);
            out.extend_from_slice(&rest[at..at + end]);
            rest = &rest[at + end..];
        }
        let (now, later) = rest.split_at(rest.len() - begun(rest));
        self.screen.process(now);
        self.observe_screen();
        out.extend_from_slice(now);
        self.held = later.to_vec();
        out
    }

    fn learn(&mut self) {
        let mut changed = false;
        for (name, left, text) in sightings(self.screen.screen()) {
            if self.resets.get(&name).is_some_and(|r| r.text == text) {
                continue;
            }
            let at = now() + left;
            self.resets.insert(name, Reset { at, text });
            changed = true;
        }
        if let Some(file) = self.look.resets.as_deref().filter(|_| changed) {
            // Without it the time is only forgotten with the session.
            let _ = keep(file, &self.resets);
        }
    }

    /// What was held back, once nothing more comes.
    pub fn flush(&mut self) -> Vec<u8> {
        let held = std::mem::take(&mut self.held);
        self.screen.process(&held);
        self.observe_screen();
        held
    }

    /// Repaints the footer when the stall or thinking timer changes while
    /// gemini-cli is quiet.
    pub fn tick(&mut self) -> Vec<u8> {
        let (stalled, thinking) = self.current_timers();
        if stalled == self.last_stalled && thinking == self.last_thinking_secs {
            return Vec::new();
        }
        self.last_stalled = stalled;
        self.last_thinking_secs = thinking;
        paint(self.screen.screen(), &self.look, &self.resets).unwrap_or_default()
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
