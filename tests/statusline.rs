//! gemini-cli's footer painted over with bars.
use gemini_rs::statusline::Overlay;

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
    let mut overlay = Overlay::new(rows, cols, false);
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
        let mut overlay = Overlay::new(10, 110, false);
        let mut out = overlay.pass(&whole.as_bytes()[..cut]);
        out.extend(overlay.pass(&whole.as_bytes()[cut..]));
        assert_eq!(
            out,
            Overlay::new(10, 110, false).pass(whole.as_bytes()),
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
    let mut overlay = Overlay::new(10, 80, true);
    assert_eq!(overlay.pass(dialog.as_bytes()), dialog.as_bytes());
    // Bytes that could begin an end of frame are only held until more is known.
    assert_eq!(overlay.pass(b"text\x1b[?20"), b"text");
    assert_eq!(overlay.flush(), b"\x1b[?20");
}
