#![cfg(unix)]
use std::path::Path;
use std::process::{Command, Output, Stdio};

/// A command with a home of its own: gemini-rs writes to gemini-cli's settings,
/// and the developer's are not to be touched.
fn at_home(program: &str) -> Command {
    let mut command = Command::new(program);
    command.env("HOME", concat!(env!("CARGO_TARGET_TMPDIR"), "/cli-home"));
    command
}

fn run(args: &[&str]) -> Output {
    at_home(env!("CARGO_BIN_EXE_gemini-rs"))
        .args(args)
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

#[test]
fn one_shot_prompt_rejects_approvals_without_a_terminal() {
    let agent = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fake-agent.sh");
    let out = run(&["--agent-path", agent, "-p", "run the tests"]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{out:?}");
    assert!(stdout.contains("tool was rejected"), "{out:?}");
}

#[test]
fn reports_an_agent_that_exits_early() {
    let out = run(&["--agent-path", "/bin/false", "-p", "hi"]);
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("agent closed the connection"), "{stderr}");
}

#[test]
fn reports_a_missing_agent() {
    let out = run(&["--agent-path", "/no/such/gemini", "-p", "hi"]);
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("/no/such/gemini"), "{stderr}");
}

#[test]
fn rejects_unknown_arguments() {
    let out = run(&["--no-such-option"]);
    assert_eq!(out.status.code(), Some(2));
}

/// Runs gemini-rs on a pseudo terminal, typing each line after its delay.
#[cfg(target_os = "linux")]
fn run_on_terminal(typed: &[(u64, &str)]) -> String {
    use std::io::Write;
    use std::thread::sleep;
    use std::time::Duration;

    let agent = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fake-agent.sh");
    let line = format!(
        "{} --classic --agent-path {agent} -p go",
        env!("CARGO_BIN_EXE_gemini-rs")
    );
    let mut child = at_home("script")
        .args(["-qec", &line, "/dev/null"])
        .env("FAKE_AGENT_DELAY", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    for (millis, text) in typed {
        sleep(Duration::from_millis(*millis));
        let _ = stdin.write_all(text.as_bytes());
    }
    let out = child.wait_with_output().unwrap();
    String::from_utf8_lossy(&out.stdout).into_owned()
}

#[cfg(target_os = "linux")]
#[test]
fn approves_an_answer_typed_at_the_prompt() {
    let out = run_on_terminal(&[(2500, "y\n")]);
    assert!(out.contains("tool was approved"), "{out}");
}

#[cfg(target_os = "linux")]
#[test]
fn ignores_input_typed_before_the_prompt_appeared() {
    let out = run_on_terminal(&[(200, "y\n"), (2500, "n\n")]);
    assert!(out.contains("tool was rejected"), "{out}");
}

#[test]
fn says_which_agent_it_is_connecting_to() {
    let out = run(&["--agent-path", "/bin/false", "-p", "hi"]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("connecting to /bin/false"), "{stderr}");
}

#[cfg(target_os = "linux")]
#[test]
fn ctrl_c_cancels_the_answer_in_an_interactive_session() {
    use std::io::Write;
    use std::thread::sleep;
    use std::time::Duration;

    let agent = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/hanging-agent.sh");
    let line = format!(
        "{} --classic --agent-path {agent}",
        env!("CARGO_BIN_EXE_gemini-rs")
    );
    let mut child = at_home("timeout")
        .args(["20", "script", "-qec", &line, "/dev/null"])
        .env("TERM", "xterm")
        .env("XDG_STATE_HOME", env!("CARGO_TARGET_TMPDIR"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    for (millis, text) in [(1500, "hang\r"), (1000, "\x03"), (1000, "/quit\r")] {
        sleep(Duration::from_millis(millis));
        let _ = stdin.write_all(text.as_bytes());
    }
    let out = child.wait_with_output().unwrap();
    let out = String::from_utf8_lossy(&out.stdout);
    assert!(out.contains("turn stopped: cancelled"), "{out}");
}

#[cfg(target_os = "linux")]
#[test]
fn answering_a_approves_the_same_command_for_the_rest_of_the_run() {
    use std::io::Write;
    use std::thread::sleep;
    use std::time::Duration;

    let agent = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/repeating-agent.sh");
    let line = format!(
        "{} --classic --agent-path {agent} -p go",
        env!("CARGO_BIN_EXE_gemini-rs")
    );
    let mut child = at_home("timeout")
        .args(["20", "script", "-qec", &line, "/dev/null"])
        .env("TERM", "xterm")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    sleep(Duration::from_millis(1500));
    let _ = stdin.write_all(b"a\r");
    let out = child.wait_with_output().unwrap();
    let out = String::from_utf8_lossy(&out.stdout);
    assert!(out.contains("answers: yes90 yes91"), "{out}");
}
#[test]
fn a_session_whose_turn_failed_can_still_be_continued() {
    let state = concat!(env!("CARGO_TARGET_TMPDIR"), "/failed-turn");
    let _ = std::fs::remove_dir_all(state);
    let workspace = format!("{state}/workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let agent = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/recording-agent.sh");
    let out = at_home(env!("CARGO_BIN_EXE_gemini-rs"))
        .args(["--agent-path", agent, "--cwd", &workspace, "-p", "fail"])
        .env("XDG_STATE_HOME", state)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(!out.status.success(), "{out:?}");
    let sessions = std::fs::read_to_string(format!("{state}/gemini-rs/sessions.json"));
    assert!(sessions.unwrap().contains("s9"));
}
#[cfg(target_os = "linux")]
#[test]
fn an_agent_that_dies_is_restarted_on_the_same_session() {
    use std::io::Write;
    use std::thread::sleep;
    use std::time::Duration;

    let state = concat!(env!("CARGO_TARGET_TMPDIR"), "/restart");
    let _ = std::fs::remove_dir_all(state);
    let workspace = format!("{state}/workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let agent = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/recording-agent.sh");
    let line = format!(
        "{} --classic --agent-path {agent} --cwd {workspace}",
        env!("CARGO_BIN_EXE_gemini-rs")
    );
    let mut child = at_home("timeout")
        .args(["20", "script", "-qec", &line, "/dev/null"])
        .env("TERM", "xterm")
        .env("XDG_STATE_HOME", state)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    for (millis, text) in [(1500, "die\r"), (1500, "again\r"), (1500, "/quit\r")] {
        sleep(Duration::from_millis(millis));
        let _ = stdin.write_all(text.as_bytes());
    }
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success(), "{out:?}");
    let log = std::fs::read_to_string(format!("{workspace}/requests.log")).unwrap();
    let after = log.split_once("session/load").expect("resumed").1;
    assert!(after.contains("again") && after.contains("s9"), "{log}");
}
#[cfg(target_os = "linux")]
const LINGERING: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/lingering-agent.sh");

#[cfg(target_os = "linux")]
fn empty_dir(name: &str) -> std::path::PathBuf {
    let dir = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[cfg(target_os = "linux")]
fn wait_for(what: impl Fn() -> bool) -> bool {
    (0..100).any(|_| {
        std::thread::sleep(std::time::Duration::from_millis(50));
        what()
    })
}

#[cfg(target_os = "linux")]
#[test]
fn closing_the_terminal_takes_the_agent_along() {
    for signal in [libc::SIGHUP, libc::SIGTERM] {
        let dir = empty_dir(&format!("signal-{signal}"));
        let mut child = at_home(env!("CARGO_BIN_EXE_gemini-rs"))
            .args(["--agent-path", LINGERING, "-p", "hi", "--cwd"])
            .arg(&dir)
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let pid = dir.join("pid");
        let read = || std::fs::read_to_string(&pid).unwrap_or_default();
        assert!(wait_for(|| read().ends_with('\n')));
        let agent_pid: i32 = read().trim().parse().unwrap();
        // SAFETY: kill only takes a process id and a signal number.
        unsafe { libc::kill(child.id() as i32, signal) };
        child.wait().unwrap();
        let gone = wait_for(|| !std::path::Path::new(&format!("/proc/{agent_pid}")).exists());
        // SAFETY: as above; this is the group the test itself started.
        unsafe { libc::kill(-agent_pid, libc::SIGKILL) };
        assert!(gone, "the agent outlived signal {signal}");
    }
}

#[cfg(target_os = "linux")]
#[test]
fn a_finished_agent_is_asked_to_stop_before_it_is_killed() {
    let dir = empty_dir("polite");
    let process = gemini_rs::process::AgentProcess::spawn(LINGERING, &dir, false).unwrap();
    assert!(wait_for(|| dir.join("pid").exists()));
    // The trap has to be in place before the signal comes.
    std::thread::sleep(std::time::Duration::from_millis(200));
    drop(process);
    assert!(dir.join("asked").exists());
}
/// A workspace for tool-agent.sh, which will make this one tool call.
#[cfg(target_os = "linux")]
fn calling(name: &str, tool: &str, arguments: &str) -> std::path::PathBuf {
    let dir = empty_dir(name);
    let call = format!(
        r#"{{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{{"name":"{tool}","arguments":{arguments}}}}}"#
    );
    std::fs::write(dir.join("call.json"), call).unwrap();
    std::fs::create_dir(dir.join("run")).unwrap();
    dir
}

#[cfg(target_os = "linux")]
fn with_tools(dir: &std::path::Path, extra: &[&str]) -> Command {
    let agent = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/tool-agent.sh");
    let mut command = at_home(env!("CARGO_BIN_EXE_gemini-rs"));
    command
        .args(["--agent-path", agent, "-p", "go", "--cwd"])
        .arg(dir)
        .args(extra)
        .env("XDG_RUNTIME_DIR", dir.join("run"))
        .env("XDG_STATE_HOME", dir.join("state"))
        .stdin(Stdio::null());
    command
}

#[cfg(target_os = "linux")]
#[test]
fn gemini_reaches_our_tools_and_is_started_without_its_own() {
    let dir = calling("own-tools", "read", r#"{"path":"hello.txt"}"#);
    std::fs::write(dir.join("hello.txt"), "from the workspace\n").unwrap();
    let out = with_tools(&dir, &[]).output().unwrap();
    assert!(out.status.success(), "{out:?}");
    let read = |file: &str| std::fs::read_to_string(dir.join(file)).unwrap();
    assert!(read("reply.json").contains("from the workspace"), "{out:?}");
    assert!(read("args").contains("--policy"), "{}", read("args"));
    assert!(read("system.md").contains("run_command"), "{out:?}");
    let shown =
        String::from_utf8_lossy(&out.stderr).into_owned() + &String::from_utf8_lossy(&out.stdout);
    assert!(!shown.contains("built-in tools"), "{shown}");
    let left = std::fs::read_dir(dir.join("run")).unwrap().count();
    assert_eq!(left, 0, "the socket directory was left behind");
}

#[cfg(target_os = "linux")]
#[test]
fn a_long_runtime_directory_does_not_stop_the_start() {
    // Unix socket paths are limited to about 100 bytes.
    let dir = calling("long-runtime", "read", r#"{"path":"call.json"}"#);
    let long = dir.join("run").join("x".repeat(120));
    std::fs::create_dir(&long).unwrap();
    let out = with_tools(&dir, &[])
        .env("XDG_RUNTIME_DIR", &long)
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    assert!(dir.join("reply.json").exists(), "{out:?}");
    assert_eq!(std::fs::read_dir(&long).unwrap().count(), 0, "{out:?}");
}

#[cfg(target_os = "linux")]
#[test]
fn images_and_pdfs_reach_the_model_as_data() {
    for (name, file, expected) in [
        ("image", "a.PNG", r#""type":"image""#),
        ("pdf", "a.pdf", r#""mimeType":"application/pdf""#),
    ] {
        let dir = calling(name, "read", &format!(r#"{{"path":"{file}"}}"#));
        std::fs::write(dir.join(file), b"\x89PNG\r\n\x1a\n\0\xff").unwrap();
        let out = with_tools(&dir, &[]).output().unwrap();
        let reply = std::fs::read_to_string(dir.join("reply.json")).unwrap();
        assert!(reply.contains(expected), "{reply} {out:?}");
        assert!(reply.contains("iVBORw0KGgoA/w=="), "{reply}");
    }
}

#[cfg(target_os = "linux")]
#[test]
fn the_system_prompt_leaves_room_for_gemini_to_list_the_skills() {
    let dir = calling("skills", "read", r#"{"path":"call.json"}"#);
    let out = with_tools(&dir, &[]).output().unwrap();
    assert!(out.status.success(), "{out:?}");
    let prompt = std::fs::read_to_string(dir.join("system.md")).unwrap();
    assert!(prompt.contains("${AgentSkills}"), "{prompt}");
}

#[test]
fn prompt_prints_what_the_model_is_told() {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("prompt-command");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join(".gemini-rs")).unwrap();
    let run = |args: &[&str]| {
        let out = at_home(env!("CARGO_BIN_EXE_gemini-rs"))
            .args(args)
            .current_dir(&dir)
            .env("HOME", &dir)
            .env_remove("GEMINI_CLI_HOME")
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        String::from_utf8(out.stdout).unwrap()
    };
    std::fs::write(dir.join(".gemini-rs/system.md"), "mine\n").unwrap();
    assert!(run(&["prompt"]).starts_with("mine"));
    let built_in = run(&["prompt", "--default"]);
    assert!(built_in.contains("${rs}read"), "{built_in}");
    assert!(built_in.contains("Working rules"), "{built_in}");
}

#[cfg(target_os = "linux")]
#[test]
fn gemini_tools_keeps_the_built_in_ones() {
    let dir = calling("gemini-tools", "read", r#"{"path":"x"}"#);
    let out = with_tools(&dir, &["--gemini-tools"]).output().unwrap();
    assert!(out.status.success(), "{out:?}");
    let read = |file: &str| std::fs::read_to_string(dir.join(file)).unwrap();
    assert!(!read("args").contains("--policy"), "{}", read("args"));
    assert!(read("system.md").is_empty());
    assert!(read("reply.json").contains("unknown tool"), "{out:?}");
}

#[cfg(target_os = "linux")]
#[test]
fn a_check_the_model_started_does_not_outlive_gemini_rs() {
    let dir = calling("check-signal", "check", "{}");
    let mut child = with_tools(&dir, &["--verify", "echo $$ >pid; sleep 30"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let read = || std::fs::read_to_string(dir.join("pid")).unwrap_or_default();
    assert!(wait_for(|| read().ends_with('\n')));
    let pid: i32 = read().trim().parse().unwrap();
    // SAFETY: kill only takes a process id and a signal number.
    unsafe { libc::kill(child.id() as i32, libc::SIGTERM) };
    child.wait().unwrap();
    let gone = wait_for(|| !std::path::Path::new(&format!("/proc/{pid}")).exists());
    // SAFETY: as above; this is the group the test itself started.
    unsafe { libc::kill(-pid, libc::SIGKILL) };
    assert!(gone, "the check outlived gemini-rs");
}

#[cfg(target_os = "linux")]
#[test]
fn shift_tab_cycles_the_permissions_and_keeps_what_was_typed() {
    use std::io::Write;
    use std::thread::sleep;
    use std::time::Duration;

    let dir = empty_dir("shift-tab");
    let agent = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/recording-agent.sh");
    let line = format!(
        "{} --classic --agent-path {agent} --cwd {}",
        env!("CARGO_BIN_EXE_gemini-rs"),
        dir.display()
    );
    let mut child = at_home("timeout")
        .args(["20", "script", "-qec", &line, "/dev/null"])
        .env("TERM", "xterm")
        .env("XDG_STATE_HOME", &dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let back_tab = "\x1b[Z";
    let typed = ["hel", back_tab, back_tab, "lo\r", back_tab, "/quit\r"];
    sleep(Duration::from_millis(1500));
    for text in typed {
        let _ = stdin.write_all(text.as_bytes());
        sleep(Duration::from_millis(500));
    }
    let out = child.wait_with_output().unwrap();
    let out = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.contains("auto-edit> ") && out.contains("plan> "),
        "{out:?}"
    );
    let log = std::fs::read_to_string(dir.join("requests.log")).unwrap();
    let sent: Vec<&str> = log
        .lines()
        .filter(|l| l.contains("session/set_mode") || l.contains("session/prompt"))
        .collect();
    assert!(sent[0].contains(r#""modeId":"plan""#), "{log}");
    assert!(sent[1].contains("hello"), "{log}");
    assert!(sent[2].contains(r#""modeId":"default""#), "{log}");
}

#[cfg(target_os = "linux")]
#[test]
fn yolo_runs_without_asking_but_not_past_the_rules() {
    for (option, command, ran) in [
        ("--no-subagents", "touch made", false),
        ("-y", "touch made", true),
        ("--yolo", "touch made", true),
        ("-y", "touch made && git push --force", false),
    ] {
        let name = format!("yolo{option}{}", command.len());
        let arguments = format!(r#"{{"command":"{command}"}}"#);
        let dir = calling(&name, "run_command", &arguments);
        let out = with_tools(&dir, &[option]).output().unwrap();
        assert!(out.status.success(), "{out:?}");
        assert_eq!(dir.join("made").exists(), ran, "{option} {command} {out:?}");
    }
}

#[test]
fn yolo_refuses_what_it_cannot_cover() {
    for other in ["--plan", "--parallel=x"] {
        let mut command = at_home(env!("CARGO_BIN_EXE_gemini-rs"));
        command.args(["-y", other.split('=').next().unwrap()]);
        if let Some((_, value)) = other.split_once('=') {
            command.arg(value);
        }
        let out = command.stdin(Stdio::null()).output().unwrap();
        assert_eq!(out.status.code(), Some(2), "{out:?}");
        let error = String::from_utf8_lossy(&out.stderr);
        assert!(error.contains("-y cannot"), "{error}");
    }
}

#[test]
fn the_sandbox_does_not_go_with_geminis_own_tools() {
    let out = run(&["--sandbox", "--gemini-tools", "-p", "go"]);
    let said = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "{out:?}");
    assert!(said.contains("--gemini-tools"), "{said}");
}
