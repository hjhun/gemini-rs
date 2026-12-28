//! gemini-cli's footer painted over with bars.
use gemini_rs::statusline::{Look, Overlay};
use std::path::Path;

const END: &str = "\x1b[?2026l";

/// A frame as gemini-cli 0.74.1 draws it: the prompt, the footer's labels and
/// values, then the cursor back up into the prompt.
fn frame(labels: &str, values: &str) -> String {
    format!("\x1b[?2026h> prompt\r\n\r\n {labels}\r\n {values}\r\n\x1b[4A\x1b[4G{END}")
}

fn footer(cells: &[(usize, &str)]) -> String {
    let mut line = String::new();
    let mut at = 0;
    for (column, text) in cells {
        line.push_str(&" ".repeat(column - at));
        line.push_str(text);
        at = column + text.chars().count();
    }
    line
}

fn usual(context: &str, quota: Option<&str>) -> String {
    let mut labels = vec![
        (0, "/model"),
        (19, "context"),
        (31, "workspace (/directory)"),
    ];
    let mut values = vec![(0, "gemini-3.8-flash"), (19, context), (31, "~/work/app")];
    if let Some(quota) = quota {
        labels.push((60, "quota"));
        values.push((60, quota));
    }
    // The last column is aligned to the right.
    labels.push((93, "sandbox"));
    values.push((90, "no sandbox"));
    frame(&footer(&labels), &footer(&values))
}

/// What the terminal shows after the frame went through.
fn shown(frame: &str, rows: u16, cols: u16) -> (Vec<String>, (u16, u16)) {
    let mut overlay = Overlay::new(rows, cols, Look::default());
    let out = overlay.pass(frame.as_bytes());
    let mut terminal = vt100::Parser::new(rows.try_into().unwrap(), cols.try_into().unwrap(), 0);
    terminal.process(&out);
    let screen = terminal.screen();
    let lines = screen
        .rows(0, cols)
        .map(|l| l.trim_end().to_string())
        .collect();
    (lines, screen.cursor_position())
}

#[test]
fn the_footer_becomes_two_lines_with_bars() {
    let (lines, cursor) = shown(&usual("34% used", Some("12% used")), 10, 110);
    assert_eq!(lines[0], "> prompt");
    assert_eq!(lines[2], " ~/work/app │ gemini-3.8-flash");
    assert_eq!(lines[3], " ctx ███░░░░░░░ 34% │ day █░░░░░░░░░ 12%");
    assert_eq!(cursor, (0, 3), "the cursor stays in the prompt");
}

#[test]
fn a_quota_that_is_not_shown_is_not_made_up() {
    let (lines, _) = shown(&usual("0% used", None), 10, 110);
    assert_eq!(lines[3], " ctx ░░░░░░░░░░ 0% │ day -");
}

#[test]
fn a_used_up_quota_is_full() {
    let (lines, _) = shown(&usual("100% used", Some("limit reached")), 10, 110);
    assert_eq!(lines[3], " ctx ██████████ 100% │ day ██████████ 100%");
}

#[test]
fn the_branch_and_a_sandbox_that_matters_are_kept() {
    let labels = footer(&[
        (0, "/model"),
        (19, "context"),
        (31, "branch"),
        (45, "sandbox"),
    ]);
    let values = footer(&[
        (0, "gemini-2.5-pro"),
        (19, "5%"),
        (31, "main"),
        (45, "untrusted"),
    ]);
    let (lines, _) = shown(&frame(&labels, &values), 10, 80);
    assert_eq!(lines[2], " (main) │ gemini-2.5-pro │ untrusted");
    assert_eq!(lines[3], " ctx █░░░░░░░░░ 5% │ day -");
}

#[test]
fn a_narrow_terminal_gets_shorter_bars_and_no_wrapping() {
    let labels = footer(&[
        (0, "/model"),
        (19, "context"),
        (30, "workspace (/directory)"),
    ]);
    let values = footer(&[
        (0, "gemini-3.8-flash"),
        (19, "50%"),
        (30, "/한글/아주/깊은/폴더"),
    ]);
    let (lines, _) = shown(&frame(&labels, &values), 10, 60);
    assert!(lines[2].contains("gemini-3.8-flash"), "{lines:?}");
    assert!(lines[3].starts_with(" ctx "), "{lines:?}");
    // At this width gemini-cli itself has left the workspace out.
    let labels = footer(&[(0, "/model"), (10, "context")]);
    let values = footer(&[(0, "pro"), (10, "50%")]);
    let (lines, _) = shown(&frame(&labels, &values), 10, 20);
    assert_eq!(lines[2], " pro");
    assert_eq!(lines[3], " ctx 50% │ day -");
}

#[test]
fn an_end_of_frame_cut_in_two_is_still_seen() {
    let whole = usual("34% used", None);
    for cut in whole.len() - END.len()..whole.len() {
        let mut overlay = Overlay::new(10, 110, Look::default());
        let mut out = overlay.pass(&whole.as_bytes()[..cut]);
        out.extend(overlay.pass(&whole.as_bytes()[cut..]));
        assert_eq!(
            out,
            Overlay::new(10, 110, Look::default()).pass(whole.as_bytes()),
            "{cut}"
        );
    }
}

#[test]
fn tmux_marks_the_end_of_a_frame_its_own_way() {
    let frame = usual("34% used", None).replace(END, "\x1bP=2s\x1b\\");
    let (lines, _) = shown(&frame, 10, 110);
    assert!(lines[3].starts_with(" ctx "), "{lines:?}");
}

#[test]
fn without_a_footer_nothing_is_touched() {
    let dialog =
        format!("\x1b[?2026hAllow this?\r\n  /model   context\r\n  1. Yes\r\n  2. No{END}");
    let mut overlay = Overlay::new(10, 80, Look::default());
    assert_eq!(overlay.pass(dialog.as_bytes()), dialog.as_bytes());
    // Bytes that could begin an end of frame are only held until more is known.
    assert_eq!(overlay.pass(b"text\x1b[?20"), b"text");
    assert_eq!(overlay.flush(), b"\x1b[?20");
}

/// The lines under the prompt once `overlay` has seen `before` and then the
/// usual footer.
fn after(overlay: &mut Overlay, before: &str) -> [String; 2] {
    let mut terminal = vt100::Parser::new(20.try_into().unwrap(), 110.try_into().unwrap(), 0);
    terminal.process(&overlay.pass(before.as_bytes()));
    let footer = format!("\x1b[2J\x1b[H{}", usual("34% used", Some("12% used")));
    terminal.process(&overlay.pass(footer.as_bytes()));
    let lines: Vec<String> = terminal.screen().rows(0, 110).collect();
    [
        lines[2].trim_end().to_string(),
        lines[3].trim_end().to_string(),
    ]
}

fn dialog(rows: &[&str]) -> String {
    format!("\x1b[2J\x1b[H {}{END}", rows.join("\r\n "))
}

#[test]
fn the_effort_is_shown_for_the_model_it_is_set_for() {
    let look = |model: &str| Look {
        effort: Some((model.to_string(), "Medium".to_string())),
        ..Look::default()
    };
    let mut overlay = Overlay::new(20, 110, look("gemini-3.8-flash"));
    let [place, _] = after(&mut overlay, "");
    assert_eq!(place, " ~/work/app │ gemini-3.8-flash (Medium)");
    let mut overlay = Overlay::new(20, 110, look("gemini-2.5-pro"));
    let [place, _] = after(&mut overlay, "");
    assert_eq!(place, " ~/work/app │ gemini-3.8-flash");
}

#[test]
fn the_time_to_the_reset_is_learned_from_the_model_dialog_and_kept() {
    let file = Path::new(env!("CARGO_TARGET_TMPDIR")).join("resets-dialog.json");
    let _ = std::fs::remove_file(&file);
    let look = || Look {
        resets: Some(file.clone()),
        ..Look::default()
    };
    let rows = [
        "│ Pro        ▬▬▬▬▬▬▬▬  40% Resets: 9:00 AM (1h 5m)   │",
        "│ Flash      ▬▬▬▬▬▬▬▬  12% Resets: 3:00 PM (5h 30m)  │",
    ];
    let mut overlay = Overlay::new(20, 110, look());
    let [_, meters] = after(&mut overlay, &dialog(&rows));
    assert!(meters.ends_with("12% (5h 30m)"), "{meters}");
    // The next session knows it without the dialog.
    let [_, meters] = after(&mut Overlay::new(20, 110, look()), "");
    assert!(meters.ends_with("12% (5h 30m)"), "{meters}");
}

#[test]
fn the_time_to_the_reset_is_learned_from_stats() {
    let footer = usual("34% used", Some("12% used"));
    let stats = format!("{}{footer}", dialog(&["12% used (Limit resets in 2h 3m)"]));
    let mut overlay = Overlay::new(20, 110, Look::default());
    let [_, meters] = after(&mut overlay, &stats);
    assert!(meters.ends_with("12% (2h 3m)"), "{meters}");
}

#[test]
fn an_old_line_still_on_the_screen_does_not_move_the_reset() {
    let file = Path::new(env!("CARGO_TARGET_TMPDIR")).join("resets-old.json");
    let row = "Flash ▬▬▬▬ 12% Resets: 3:00 PM (5h 30m)";
    // Learned an hour ago, with 4h 30m left now.
    let then = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
        + 4 * 3600
        + 30 * 60;
    let kept = serde_json::json!({"flash": {"at": then, "text": row}});
    std::fs::write(&file, kept.to_string()).unwrap();
    let look = Look {
        resets: Some(file),
        ..Look::default()
    };
    let [_, meters] = after(&mut Overlay::new(20, 110, look), &dialog(&[row]));
    assert!(meters.ends_with("12% (4h 30m)"), "{meters}");
}

#[test]
fn the_sign_of_a_replaced_prompt_becomes_our_name() {
    let face = "|\u{2310}\u{25a0}_\u{25a0}|";
    // At the right of the line above the input, as gemini-cli draws it.
    let row = format!(" Shift+Tab to accept edits{}{face}", " ".repeat(60));
    let typed = format!("> {face}");
    let footer = usual("34% used", None).replace("> prompt", &format!("{row}\r\n{typed}"));
    let (lines, cursor) = shown(&footer, 10, 110);
    assert!(lines[0].ends_with(" ✦ gemini-rs"), "{lines:?}");
    assert!(
        lines[0].starts_with(" Shift+Tab to accept edits"),
        "{lines:?}"
    );
    assert_eq!(
        lines[0].chars().count(),
        row.chars().count(),
        "it ends where the face did"
    );
    assert_eq!(lines[1], typed, "what is typed is the user's");
    assert_eq!(cursor.1, 3);
    // On a narrow terminal it is at the left.
    let footer = usual("34% used", None).replace("> prompt", &format!(" {face}"));
    let (lines, _) = shown(&footer, 10, 110);
    assert_eq!(lines[0], " ✦ gemini-rs");
}

#[test]
fn stalled_turn_is_shown_and_repainted_on_tick() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};

    let stall = Arc::new(AtomicU64::new(0));
    let look = Look {
        stall: Some(Arc::clone(&stall)),
        ..Look::default()
    };
    let mut overlay = Overlay::new(20, 110, look);
    let [_, meters] = after(&mut overlay, "");
    assert!(!meters.contains("stalled"), "{meters}");
    assert!(overlay.tick().is_empty());

    stall.store(95, Ordering::Relaxed);
    let repainted = overlay.tick();
    assert!(!repainted.is_empty(), "expected repaint on stall change");
    let text = String::from_utf8_lossy(&repainted);
    assert!(text.contains("stalled 95s (Esc)"), "{text}");
    // Unchanged stall counter produces no extra repaint.
    assert!(overlay.tick().is_empty());

    // Clearing the stall counter repaints without the warning.
    stall.store(0, Ordering::Relaxed);
    let cleared = overlay.tick();
    assert!(!cleared.is_empty());
    assert!(!String::from_utf8_lossy(&cleared).contains("stalled"));
}

#[test]
fn spinner_only_redraws_do_not_advance_screen_progress_and_show_thinking() {
    use gemini_rs::relay::Watch;
    use std::sync::Arc;
    use std::sync::atomic::Ordering;

    let watch = Arc::new(Watch::default());
    let look = Look {
        stall: Some(Arc::clone(&watch.stalled)),
        watch: Some(Arc::clone(&watch)),
        ..Look::default()
    };
    let mut overlay = Overlay::new(20, 110, look);

    let frame = |status: &str| {
        format!(
            "\x1b[2J\x1b[H{status}\n{}\x1b[?2026l",
            usual("34% used", Some("88% left"))
        )
    };

    overlay.pass(frame("⠋ Thinking... (esc to cancel, 12s)").as_bytes());
    assert!(watch.thinking.load(Ordering::Relaxed));
    let baseline = watch.screen_progress.load(Ordering::Relaxed);

    // Spinner glyph and elapsed seconds change, but normalized text is unchanged.
    overlay.pass(frame("⠙ Thinking... (esc to cancel, 13s)").as_bytes());
    assert_eq!(watch.screen_progress.load(Ordering::Relaxed), baseline);

    // Real thought summary / content change advances screen_progress.
    overlay.pass(frame("⠹ Analyzing src/client.rs (esc to cancel, 14s)").as_bytes());
    assert!(watch.screen_progress.load(Ordering::Relaxed) > baseline);

    // Footer shows `thinking 45s` before stalled takes precedence.
    watch.thinking_secs.store(45, Ordering::Relaxed);
    let repainted = overlay.tick();
    let text = String::from_utf8_lossy(&repainted);
    assert!(text.contains("thinking 45s"), "{text}");
    assert!(!text.contains("stalled"), "{text}");

    watch.stalled.store(95, Ordering::Relaxed);
    let repainted = overlay.tick();
    let text = String::from_utf8_lossy(&repainted);
    assert!(text.contains("stalled 95s (Esc)"), "{text}");
    assert!(!text.contains("thinking 45s"), "{text}");
}
