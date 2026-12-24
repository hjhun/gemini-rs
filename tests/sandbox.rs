#![cfg(target_os = "linux")]
//! With the sandbox on, a command writes in the workspace only, reaches no
//! network and none of the sockets that would lead out.
use gemini_rs::permissions::Permissions;
use gemini_rs::sandbox::{self, Settings};
use gemini_rs::verify;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicUsize;
use std::time::Duration;

fn dir(name: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("sandbox-{name}"));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir.canonicalize().unwrap()
}

fn run(command: &str, directory: &Path) -> (Option<i32>, String) {
    static INTERRUPTS: AtomicUsize = AtomicUsize::new(0);
    let limit = Duration::from_secs(20);
    let ran = verify::run_limited(command, directory, &INTERRUPTS, 4000, limit).unwrap();
    (ran.code, ran.output)
}

#[test]
fn it_is_set_in_the_users_file_and_never_by_the_repository() {
    let dir = dir("config");
    let user = dir.join("permissions.json");
    let load = |text: &str| {
        fs::write(&user, text).unwrap();
        Permissions::load(&user, &dir)
    };
    assert!(load("{}").unwrap().sandbox.is_none());
    assert!(load(r#"{"sandbox": false}"#).unwrap().sandbox.is_none());
    let on = load(r#"{"sandbox": true}"#).unwrap().sandbox.unwrap();
    assert!(!on.network && on.writable.is_empty());
    let wide = load(r#"{"sandbox": {"network": true, "writable": ["/var/cache/x"]}}"#);
    let wide = wide.unwrap().sandbox.unwrap();
    assert!(wide.network);
    assert_eq!(wide.writable, [PathBuf::from("/var/cache/x")]);
    for bad in [r#"{"sandbox": "yes"}"#, r#"{"sandbox": {"net": true}}"#] {
        assert!(load(bad).is_err(), "{bad}");
    }
    fs::write(&user, "{}").unwrap();
    fs::write(dir.join(".gemini-rs.json"), r#"{"sandbox": false}"#).unwrap();
    assert!(Permissions::load(&user, &dir).is_err());
}

#[test]
fn a_sandboxed_command_stays_in_the_workspace() {
    let workspace = dir("run");
    let outside = dir("outside");
    fs::create_dir_all(workspace.join(".git/hooks")).unwrap();
    // Everything from here on in this process runs sandboxed.
    if let Err(e) = sandbox::enable(Settings::default(), &workspace) {
        eprintln!("skipped, no usable bwrap: {e}");
        return;
    }
    let (code, out) = run("echo made > in.txt && cat in.txt", &workspace);
    assert_eq!((code, out.trim()), (Some(0), "made"));
    let escape = format!("echo x > {}/out.txt", outside.display());
    assert_ne!(run(&escape, &workspace).0, Some(0));
    assert!(!outside.join("out.txt").exists());
    // A hook would run later, outside.
    assert_ne!(run("echo x > .git/hooks/pre-commit", &workspace).0, Some(0));
    let (_, devices) = run("tail -n +3 /proc/net/dev | cut -d: -f1", &workspace);
    assert_eq!(devices.trim(), "lo");
    let (_, sockets) = run("ls -A /run", &workspace);
    assert!(
        !sockets.contains("docker") && !sockets.contains("user"),
        "{sockets}"
    );
    assert_eq!(run("exit 7", &workspace).0, Some(7));
}

#[test]
fn a_workspace_that_holds_the_home_directory_is_refused() {
    for wide in ["/", env!("HOME")] {
        let refused = sandbox::enable(Settings::default(), Path::new(wide));
        assert!(refused.is_err(), "{wide}");
    }
}
