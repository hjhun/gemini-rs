#![cfg(target_os = "linux")]
//! gemini-cli's own screen with gemini-rs's tools behind it.
use serde_json::{Value, json};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const AGENT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/native-agent.sh");
const BIN: &str = env!("CARGO_BIN_EXE_gemini-rs");

fn workspace(name: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("native-{name}"));
    let _ = fs::remove_dir_all(&dir);
    for sub in ["ws", "home", "run"] {
        fs::create_dir_all(dir.join(sub)).unwrap();
    }
    fs::write(dir.join("ws/a.txt"), "inside\n").unwrap();
    fs::write(dir.join("ws/.env"), "TOKEN=hunter2\n").unwrap();
    fs::write(dir.join("outside.txt"), "elsewhere\n").unwrap();
    dir.canonicalize().unwrap()
}

fn call(id: u64, name: &str, arguments: Value) -> String {
    json!({"jsonrpc": "2.0", "id": id, "method": "tools/call",
           "params": {"name": name, "arguments": arguments}})
    .to_string()
}

/// Runs gemini-rs on a terminal, with these calls for the stand-in to make.
fn start(dir: &Path, options: &str, calls: &[String]) -> String {
    let lines: String = calls.iter().map(|c| format!("{c}\n")).collect();
    fs::write(dir.join("ws/calls.jsonl"), lines).unwrap();
    let line = format!(
        "{BIN} --agent-path {AGENT} --cwd {} {options}",
        dir.join("ws").display()
    );
    let out = Command::new("timeout")
        .args(["30", "script", "-qec", &line, "/dev/null"])
        .env("HOME", dir.join("home"))
        .env_remove("GEMINI_CLI_HOME")
        .env_remove("XDG_CONFIG_HOME")
        .env_remove("XDG_DATA_HOME")
        .env("XDG_STATE_HOME", dir.join("state"))
        .env("XDG_RUNTIME_DIR", dir.join("run"))
        .stdin(Stdio::null())
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn read(dir: &Path, file: &str) -> String {
    fs::read_to_string(dir.join("ws").join(file)).unwrap_or_default()
}

/// The result text of the call with this id, and whether it failed.
fn reply(dir: &Path, id: u64) -> (String, bool) {
    let replies = read(dir, "replies.jsonl");
    let reply = replies
        .lines()
        .map(|l| serde_json::from_str::<Value>(l).unwrap())
        .find(|r| r["id"] == id)
        .unwrap_or_else(|| panic!("no reply {id}: {replies}"));
    let text = reply["result"]["content"][0]["text"].as_str().unwrap();
    (text.into(), reply["result"]["isError"] == true)
}

#[test]
fn starts_the_gemini_screen_with_our_tools_in_place_of_its_own() {
    let dir = workspace("screen");
    let calls = [call(3, "read", json!({"path": "a.txt"}))];
    let out = start(&dir, "", &calls);
    let args = read(&dir, "args");
    assert!(
        args.contains("--policy") && !args.contains("--acp"),
        "{args} {out}"
    );
    assert!(read(&dir, "system.md").contains("run_command"), "{out}");
    let policy = read(&dir, "policy.toml");
    assert!(policy.contains("run_shell_command"), "{policy}");
    let listed = read(&dir, "replies.jsonl");
    for name in ["read", "read_outside", "edit", "run_command", "delegate"] {
        assert!(listed.contains(&format!(r#""name":"{name}""#)), "{listed}");
    }
    assert!(reply(&dir, 3).0.contains("inside"), "{out}");
    assert_eq!(fs::read_dir(dir.join("run")).unwrap().count(), 0);
    // gemini-cli gives up on a call after ten minutes unless told otherwise.
    let manifest = dir.join("home/.local/share/gemini-rs/extension/gemini-extension.json");
    let manifest: Value = serde_json::from_str(&fs::read_to_string(manifest).unwrap()).unwrap();
    assert!(
        manifest["mcpServers"]["grs"]["timeout"].as_u64() > Some(30 * 60 * 1000),
        "{manifest}"
    );
    // /review goes to the model, with what the user typed after it.
    let command =
        fs::read_to_string(dir.join("home/.local/share/gemini-rs/extension/commands/review.toml"))
            .unwrap();
    assert!(
        command.contains("mcp_grs_review") && command.contains("{{args}}"),
        "{command}"
    );
    // The extension is registered once, not at every start.
    start(&dir, "", &calls);
    let links = fs::read_to_string(dir.join("home/links")).unwrap();
    assert_eq!(links.lines().count(), 1, "{links}");
}

#[test]
fn what_gemini_does_not_ask_about_stays_inside_and_rules_still_hold() {
    let dir = workspace("rules");
    let outside = dir.join("outside.txt").display().to_string();
    fs::create_dir_all(dir.join("home/.config/gemini-rs")).unwrap();
    fs::write(
        dir.join("home/.config/gemini-rs/permissions.json"),
        r#"{"deny": ["*forbidden*"]}"#,
    )
    .unwrap();
    let calls = [
        call(3, "read", json!({"path": outside})),
        call(4, "read", json!({"path": ".env"})),
        call(5, "read_outside", json!({"path": outside})),
        // gemini-cli has already asked about what changes things.
        call(
            6,
            "edit",
            json!({"path": "a.txt", "old_string": "inside", "new_string": "changed"}),
        ),
        call(7, "run_command", json!({"command": "touch forbidden"})),
        call(8, "run_command", json!({"command": "git push --force"})),
    ];
    start(&dir, "", &calls);
    for id in [3, 4] {
        let (text, failed) = reply(&dir, id);
        assert!(failed && text.contains("read_outside"), "{text}");
    }
    assert_eq!(reply(&dir, 5), ("1\telsewhere\n".into(), false));
    assert!(!reply(&dir, 6).1);
    assert_eq!(read(&dir, "a.txt"), "changed\n");
    for id in [7, 8] {
        let (text, failed) = reply(&dir, id);
        assert!(failed && text.contains("policy"), "{text}");
    }
    assert!(!dir.join("ws/forbidden").exists());
}

#[test]
fn gemini_tools_leaves_gemini_as_it_is() {
    let dir = workspace("builtin");
    start(&dir, "--gemini-tools", &[]);
    assert!(!read(&dir, "args").contains("--policy"));
    assert!(read(&dir, "system.md").is_empty());
}

#[test]
fn the_extension_offers_nothing_to_a_gemini_started_by_hand() {
    let mut child = Command::new(BIN)
        .arg("mcp-proxy")
        .env_remove("GEMINI_RS_SOCKET")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let list = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"});
    writeln!(child.stdin.take().unwrap(), "{list}").unwrap();
    let out = child.wait_with_output().unwrap();
    let reply: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(reply["result"]["tools"], json!([]));
}

#[test]
fn yolo_starts_the_gemini_screen_in_yolo_mode() {
    let dir = workspace("yolo");
    start(&dir, "-y", &[]);
    let args = read(&dir, "args");
    assert!(args.contains("--approval-mode\nyolo\n"), "{args}");
}

#[test]
fn mcp_proxy_fails_instead_of_serving_empty_tools_when_socket_is_unreachable() {
    let mut child = Command::new(BIN)
        .arg("mcp-proxy")
        .env("GEMINI_RS_SOCKET", "/nonexistent/gemini-rs-missing.sock")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let list = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"});
    let _ = writeln!(child.stdin.take().unwrap(), "{list}");
    let out = child.wait_with_output().unwrap();
    assert!(
        !out.status.success(),
        "expected failure on unreachable socket, got stdout={}",
        String::from_utf8_lossy(&out.stdout)
    );
}

#[test]
fn mcp_proxy_recovers_socket_from_parent_when_env_is_cleared_or_unexpanded() {
    use std::io::{BufRead, BufReader};
    use std::os::unix::net::UnixListener;
    use std::thread;

    let dir = workspace("proxy-parent");
    let sock = dir.join("run/s");
    let listener = UnixListener::bind(&sock).unwrap();
    let server = thread::spawn(move || {
        for _ in 0..2 {
            let (mut stream, _) = listener.accept().unwrap();
            let mut line = String::new();
            BufReader::new(stream.try_clone().unwrap())
                .read_line(&mut line)
                .unwrap();
            let reply = json!({"jsonrpc": "2.0", "id": 1, "result": {"tools": [{"name": "read"}]}});
            writeln!(stream, "{reply}").unwrap();
        }
    });

    let list = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}).to_string();
    for override_env in ["", "$GEMINI_RS_SOCKET"] {
        let mut child = Command::new("sh")
            .args(["-c", r#"GEMINI_RS_SOCKET="$1" "$2" mcp-proxy"#])
            .arg("--")
            .arg(override_env)
            .arg(BIN)
            .env("GEMINI_RS_SOCKET", &sock)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdin = child.stdin.take().unwrap();
        writeln!(stdin, "{list}").unwrap();
        let mut line = String::new();
        BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        drop(stdin);
        let out = child.wait_with_output().unwrap();
        assert!(
            out.status.success(),
            "override={override_env:?} stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
        let reply: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(
            reply["result"]["tools"][0]["name"], "read",
            "override={override_env:?} reply={reply}"
        );
    }
    server.join().unwrap();
}

#[test]
fn falls_back_to_gemini_tools_when_grs_is_blocked_by_mcp_allowed() {
    let dir = workspace("mcp-allowed");
    fs::create_dir_all(dir.join("home/.gemini")).unwrap();
    fs::write(
        dir.join("home/.gemini/settings.json"),
        r#"{"mcp": {"allowed": ["other-server"]}}"#,
    )
    .unwrap();
    let out = start(&dir, "", &[]);
    assert!(!read(&dir, "args").contains("--policy"), "{out}");
    assert!(read(&dir, "system.md").is_empty(), "{out}");
    assert!(out.contains("mcp.allowed"), "{out}");
}

#[test]
fn falls_back_to_gemini_tools_when_extension_is_disabled() {
    let dir = workspace("ext-disabled");
    fs::create_dir_all(dir.join("home/.gemini/extensions")).unwrap();
    fs::write(
        dir.join("home/.gemini/extensions/extension-enablement.json"),
        r#"{"gemini-rs": {"overrides": ["!/*"]}}"#,
    )
    .unwrap();
    let out = start(&dir, "", &[]);
    assert!(!read(&dir, "args").contains("--policy"), "{out}");
    assert!(read(&dir, "system.md").is_empty(), "{out}");
    assert!(out.contains("extension"), "{out}");
}

#[test]
fn falls_back_to_gemini_tools_when_grs_is_disabled_in_mcp_enablement() {
    let dir = workspace("mcp-disabled");
    fs::create_dir_all(dir.join("home/.gemini")).unwrap();
    fs::write(
        dir.join("home/.gemini/mcp-server-enablement.json"),
        r#"{"grs": {"enabled": false}}"#,
    )
    .unwrap();
    let out = start(&dir, "", &[]);
    assert!(!read(&dir, "args").contains("--policy"), "{out}");
    assert!(read(&dir, "system.md").is_empty(), "{out}");
    assert!(out.contains("disabled"), "{out}");
}

#[test]
fn falls_back_to_gemini_tools_when_folder_is_explicitly_untrusted() {
    let dir = workspace("untrusted");
    fs::create_dir_all(dir.join("home/.gemini")).unwrap();
    let ws = dir.join("ws");
    fs::write(
        dir.join("home/.gemini/trustedFolders.json"),
        json!({ ws.display().to_string(): "DO_NOT_TRUST" }).to_string(),
    )
    .unwrap();
    let out = start(&dir, "", &[]);
    assert!(!read(&dir, "args").contains("--policy"), "{out}");
    assert!(read(&dir, "system.md").is_empty(), "{out}");
    assert!(out.contains("trust"), "{out}");
}

fn start_with_env(dir: &Path, options: &str, envs: &[(&str, Option<&str>)]) -> String {
    fs::write(dir.join("ws/calls.jsonl"), "").unwrap();
    let line = format!(
        "{BIN} --agent-path {AGENT} --cwd {} {options}",
        dir.join("ws").display()
    );
    let mut cmd = Command::new("timeout");
    cmd.args(["30", "script", "-qec", &line, "/dev/null"])
        .env("HOME", dir.join("home"))
        .env_remove("GEMINI_CLI_HOME")
        .env_remove("XDG_CONFIG_HOME")
        .env_remove("XDG_DATA_HOME")
        .env("XDG_STATE_HOME", dir.join("state"))
        .env("XDG_RUNTIME_DIR", dir.join("run"))
        .stdin(Stdio::null());
    for (k, v) in envs {
        match v {
            Some(val) => {
                cmd.env(k, val);
            }
            None => {
                cmd.env_remove(k);
            }
        }
    }
    let out = cmd.output().unwrap();
    String::from_utf8_lossy(&out.stdout).into_owned()
}

#[test]
fn sets_force_file_storage_in_headless_session_and_respects_overrides() {
    let dir = workspace("keyring");
    // Headless (no DISPLAY/WAYLAND_DISPLAY, no D-Bus) -> sets GEMINI_FORCE_FILE_STORAGE=true.
    let out = start_with_env(
        &dir,
        "",
        &[
            ("DISPLAY", None),
            ("WAYLAND_DISPLAY", None),
            ("DBUS_SESSION_BUS_ADDRESS", None),
            ("GEMINI_FORCE_FILE_STORAGE", None),
        ],
    );
    assert_eq!(
        fs::read_to_string(dir.join("home/force_file_storage")).unwrap_or_default(),
        "true",
        "{out}"
    );

    // Graphical session -> leaves GEMINI_FORCE_FILE_STORAGE unset.
    let out = start_with_env(
        &dir,
        "",
        &[
            ("DISPLAY", Some(":0")),
            ("WAYLAND_DISPLAY", None),
            ("GEMINI_FORCE_FILE_STORAGE", None),
        ],
    );
    assert_eq!(
        fs::read_to_string(dir.join("home/force_file_storage")).unwrap_or_default(),
        "",
        "{out}"
    );

    // Explicit user override -> preserved even in headless session.
    let out = start_with_env(
        &dir,
        "",
        &[
            ("DISPLAY", None),
            ("WAYLAND_DISPLAY", None),
            ("DBUS_SESSION_BUS_ADDRESS", None),
            ("GEMINI_FORCE_FILE_STORAGE", Some("false")),
        ],
    );
    assert_eq!(
        fs::read_to_string(dir.join("home/force_file_storage")).unwrap_or_default(),
        "false",
        "{out}"
    );
}

#[test]
fn relinks_extension_when_integrity_record_is_missing() {
    let dir = workspace("relink-integrity");
    start(&dir, "", &[]);
    let links = fs::read_to_string(dir.join("home/links")).unwrap();
    assert_eq!(links.lines().count(), 1, "{links}");

    // Simulate user resetting ~/.gemini/extension-integrity.json.
    fs::remove_file(dir.join("home/.gemini/extension-integrity.json")).unwrap();
    start(&dir, "", &[]);
    let links = fs::read_to_string(dir.join("home/links")).unwrap();
    assert_eq!(links.lines().count(), 2, "{links}");
}
