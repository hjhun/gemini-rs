//! gemini-cli's screen as it reaches the user's terminal, through gemini-rs.
use std::fs::{self, File};
use std::io::Read;
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_gemini-rs");
const LIMIT: Duration = Duration::from_secs(30);

fn window(rows: u16, columns: u16) -> libc::winsize {
    libc::winsize {
        ws_row: rows,
        ws_col: columns,
        ws_xpixel: 0,
        ws_ypixel: 0,
    }
}

fn modes(terminal: &File) -> (u32, u32, u32) {
    // SAFETY: a zeroed termios is valid to be written to.
    unsafe {
        let mut modes: libc::termios = std::mem::zeroed();
        assert_eq!(libc::tcgetattr(terminal.as_raw_fd(), &mut modes), 0);
        (modes.c_iflag, modes.c_oflag, modes.c_lflag)
    }
}

/// Runs gemini-rs with `options` on a terminal of 30 by 100, resizes it to 40 by
/// 90 once gemini has drawn, and returns all the terminal was given.
fn run(name: &str, options: &[&str]) -> String {
    let root = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("screen-{name}"));
    let _ = fs::remove_dir_all(&root);
    let (home, workspace) = (root.join("home"), root.join("ws"));
    fs::create_dir_all(home.join(".gemini")).unwrap();
    fs::create_dir_all(&workspace).unwrap();
    let agent = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/screen-agent.sh");
    fs::set_permissions(&agent, fs::Permissions::from_mode(0o755)).unwrap();

    let (mut master, mut slave) = (-1, -1);
    // SAFETY: openpty fills in the descriptors; the name and modes are not given.
    let opened = unsafe {
        libc::openpty(
            &mut master,
            &mut slave,
            std::ptr::null_mut(),
            std::ptr::null(),
            &window(30, 100),
        )
    };
    assert_eq!(opened, 0);
    // SAFETY: both were just opened and belong to nothing else.
    let (master, slave) = unsafe { (File::from_raw_fd(master), File::from_raw_fd(slave)) };
    // SAFETY: only sets a flag on a descriptor we own.
    unsafe { libc::fcntl(master.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) };
    let before = modes(&slave);

    let mut command = Command::new(BIN);
    command
        .args(options)
        .arg("--agent-path")
        .arg(&agent)
        .arg("--cwd")
        .arg(&workspace)
        .current_dir(&workspace)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", &home)
        .stdin(Stdio::from(slave.try_clone().unwrap()))
        .stdout(Stdio::from(slave.try_clone().unwrap()))
        .stderr(Stdio::from(slave.try_clone().unwrap()));
    // SAFETY: between fork and exec only async signal safe calls are made.
    unsafe {
        command.pre_exec(|| {
            libc::setsid();
            libc::ioctl(0, libc::TIOCSCTTY, 0);
            Ok(())
        });
    }
    let mut child = command.spawn().unwrap();
    drop(command);

    let shown = Arc::new(Mutex::new(Vec::new()));
    let (mut reader, seen) = (master.try_clone().unwrap(), Arc::clone(&shown));
    thread::spawn(move || {
        let mut buffer = [0; 4096];
        while let Ok(n @ 1..) = reader.read(&mut buffer) {
            seen.lock().unwrap().extend_from_slice(&buffer[..n]);
        }
    });
    let text = || String::from_utf8_lossy(&shown.lock().unwrap()).into_owned();
    let started = Instant::now();
    while !text().contains("ready ") {
        assert!(started.elapsed() < LIMIT, "gemini never drew: {}", text());
        thread::sleep(Duration::from_millis(20));
    }
    // SAFETY: the call only reads the size.
    unsafe { libc::ioctl(master.as_raw_fd(), libc::TIOCSWINSZ, &window(40, 90)) };
    while child.try_wait().unwrap().is_none() {
        assert!(started.elapsed() < LIMIT, "gemini-rs hangs: {}", text());
        thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(modes(&slave), before, "the terminal is as it was");
    // Lets the reader see the hang-up, so that nothing is still on its way.
    drop(slave);
    thread::sleep(Duration::from_millis(200));
    text()
}

fn all_is_there(text: &str) {
    for i in 0..3000 {
        assert!(text.contains(&format!("line {i} ")), "line {i} was lost");
    }
    assert!(!text.contains("not a terminal"), "{text}");
    assert!(text.contains("ready 30 100"), "gemini sees the size");
    assert!(text.contains("resized 40 90"), "and its change");
    assert!(text.contains("the end"), "what was written last arrives");
    // One end of line each, not one of gemini's terminal and one of ours.
    assert!(!text.contains("....\r\r\n"), "line ends were doubled");
}

#[test]
fn the_output_arrives_whole_with_the_footer_painted_over() {
    let text = run("painted", &[]);
    all_is_there(&text);
    assert!(text.contains("34%"), "{text}");
    assert!(text.contains("ctx "), "no bars");
}

#[test]
fn without_the_statusline_gemini_writes_to_the_terminal_itself() {
    let text = run("plain", &["--no-statusline"]);
    all_is_there(&text);
    assert!(!text.contains("ctx "), "painted over all the same");
}
