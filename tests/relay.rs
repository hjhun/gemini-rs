//! What happens to what the user types on its way to gemini-cli.
use gemini_rs::relay::{Keys, PAUSE};
use std::time::{Duration, Instant};

/// How much goes on at once, and how long the rest has to wait.
fn typed(keys: &mut Keys, at: Instant, chunk: &str) -> (usize, Duration) {
    keys.pass(chunk.as_bytes(), at)
}

#[test]
fn an_enter_on_the_heels_of_korean_waits() {
    let start = Instant::now();
    let mut keys = Keys::default();
    // An input method ends its syllable and sends Enter in one piece.
    assert_eq!(typed(&mut keys, start, "글\r"), (3, PAUSE));
    // Or in two, one right after the other.
    assert_eq!(typed(&mut keys, start, "글"), (3, Duration::ZERO));
    let soon = start + Duration::from_millis(10);
    let (at_once, wait) = typed(&mut keys, soon, "\r");
    assert_eq!((at_once, wait), (0, PAUSE - Duration::from_millis(10)));
}

#[test]
fn other_typing_is_not_held_up() {
    let start = Instant::now();
    let none = Duration::ZERO;
    let mut keys = Keys::default();
    assert_eq!(typed(&mut keys, start, "ls\r"), (3, none));
    assert_eq!(typed(&mut keys, start, "\x1b\r"), (2, none));
    typed(&mut keys, start, "글");
    // Long after the syllable.
    let later = start + PAUSE * 2;
    assert_eq!(typed(&mut keys, later, "\r"), (1, none));
    typed(&mut keys, later, "글 x");
    assert_eq!(typed(&mut keys, later, "\r"), (1, none));
}

#[test]
fn pasted_text_goes_on_as_it_came() {
    let start = Instant::now();
    let none = Duration::ZERO;
    let mut keys = Keys::default();
    // Without paste markers: more than one line, or too much to have been typed.
    let lines = "한 줄\r두 줄\r";
    assert_eq!(typed(&mut keys, start, lines), (lines.len(), none));
    let long = format!("{}\r", "긴".repeat(40));
    assert_eq!(typed(&mut keys, start, &long), (long.len(), none));
    // With them, however small the pieces.
    let mut keys = Keys::default();
    typed(&mut keys, start, "\x1b[200~");
    assert_eq!(typed(&mut keys, start, "글\r"), (4, none));
    typed(&mut keys, start, "\x1b[201~");
    assert_eq!(typed(&mut keys, start, "글\r"), (3, PAUSE));
}
