use gemini_rs::ui::sanitize;

#[test]
fn neutralizes_terminal_control_sequences() {
    let shown = sanitize("rm -rf /\r\x1b[2Kls\u{9b}31m");
    assert!(!shown.chars().any(|c| c.is_control()), "{shown:?}");
    assert!(shown.contains("rm -rf /"));
}

#[test]
fn neutralizes_bidirectional_overrides() {
    assert!(!sanitize("a\u{202e}b").contains('\u{202e}'));
}

#[test]
fn keeps_newlines_tabs_and_unicode() {
    assert_eq!(sanitize("한글\n\tok"), "한글\n\tok");
}
