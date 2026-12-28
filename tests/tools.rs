#![cfg(unix)]
//! gemini-rs's own tools, as the model calls them.
use gemini_rs::client::{Access, Client, Transport, Ui};
use gemini_rs::policy::ToolRequest;
use gemini_rs::{session, tools};
use serde_json::{Value, json};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

fn dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("gemini-rs-tools-{}-{name}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(dir.join("ws/src")).unwrap();
    fs::write(
        dir.join("ws/src/a.c"),
        "int one;\nint two;\nint one_more;\n",
    )
    .unwrap();
    fs::write(dir.join("ws/.env"), "TOKEN=hunter2\n").unwrap();
    fs::write(dir.join("outside.txt"), "elsewhere\n").unwrap();
    dir.canonicalize().unwrap().join("ws")
}

struct Unused;

impl Transport for Unused {
    fn send(&mut self, _: &Value) -> io::Result<()> {
        Ok(())
    }
    fn recv(&mut self, _: Option<Duration>) -> io::Result<Value> {
        Err(io::ErrorKind::UnexpectedEof.into())
    }
}

#[derive(Default)]
struct User {
    yes: bool,
    asked: Vec<ToolRequest>,
}

impl Ui for User {
    fn agent_text(&mut self, _: &str) {}
    fn notice(&mut self, _: &str) {}
    fn approve(&mut self, request: &ToolRequest) -> bool {
        self.asked.push(request.clone());
        self.yes
    }
}

type Session = Client<Unused, User>;

fn session(workspace: &Path, yes: bool) -> Session {
    let user = User { yes, asked: vec![] };
    Client::new(Unused, user, workspace.to_path_buf())
}

fn call(c: &mut Session, name: &str, args: Value) -> Result<String, String> {
    let (text, failed) = c.call_tool(name, &args);
    if failed { Err(text) } else { Ok(text) }
}

#[test]
fn reads_lists_and_searches_without_asking() {
    let ws = dir("read");
    let mut c = session(&ws, false);
    let read = call(&mut c, "read", json!({"path": "src/a.c"})).unwrap();
    assert!(
        read.contains("1\tint one;") && read.contains("3\tint one_more;"),
        "{read}"
    );
    let part = call(
        &mut c,
        "read",
        json!({"path": "src/a.c", "offset": 2, "limit": 1}),
    )
    .unwrap();
    assert!(
        part.contains("int two;") && !part.contains("int one;"),
        "{part}"
    );
    assert!(part.contains("offset"), "says there is more: {part}");
    let list = call(&mut c, "list", json!({})).unwrap();
    assert!(list.contains("src/"), "{list}");
    let found = call(&mut c, "search", json!({"pattern": "one\\w*"})).unwrap();
    assert!(found.contains("src/a.c:3: int one_more;"), "{found}");
    let files = call(&mut c, "find_files", json!({"pattern": "*.c"})).unwrap();
    assert!(files.contains("src/a.c"), "{files}");
    assert!(c.ui.asked.is_empty());
}

#[test]
fn secrets_and_files_outside_need_the_user_and_are_not_searched() {
    let ws = dir("secret");
    let mut c = session(&ws, false);
    for path in [".env", "../outside.txt"] {
        assert!(
            call(&mut c, "read", json!({"path": path})).is_err(),
            "{path}"
        );
    }
    assert_eq!(c.ui.asked.len(), 2);
    let found = call(&mut c, "search", json!({"pattern": "hunter2"})).unwrap();
    assert!(
        !found.contains("hunter2\n") && !found.contains(".env"),
        "{found}"
    );
    c.ui.yes = true;
    let read = call(&mut c, "read", json!({"path": "../outside.txt"})).unwrap();
    assert!(read.contains("elsewhere"));
}

#[test]
fn an_edit_is_shown_as_a_diff_and_made_only_if_approved() {
    let ws = dir("edit");
    let change = json!({"path": "src/a.c", "old_string": "int two;", "new_string": "int 2;"});
    let mut c = session(&ws, false);
    assert!(call(&mut c, "edit", change.clone()).is_err());
    assert!(
        fs::read_to_string(ws.join("src/a.c"))
            .unwrap()
            .contains("int two;")
    );
    let diff = &c.ui.asked[0].diffs[0];
    assert!(diff.old.contains("int two;") && diff.new.contains("int 2;"));
    assert_eq!(c.info.changes, 0);
    c.ui.yes = true;
    call(&mut c, "edit", change).unwrap();
    assert!(
        fs::read_to_string(ws.join("src/a.c"))
            .unwrap()
            .contains("int 2;")
    );
    assert!(c.info.changes > 0);
}

#[test]
fn an_edit_that_is_not_exact_changes_nothing_and_asks_nothing() {
    let ws = dir("inexact");
    let mut c = session(&ws, true);
    let edit = |old: &str| json!({"path": "src/a.c", "old_string": old, "new_string": "x"});
    let missing = call(&mut c, "edit", edit("int three;")).unwrap_err();
    assert!(missing.contains("not found"), "{missing}");
    let twice = call(&mut c, "edit", edit("int one")).unwrap_err();
    assert!(twice.contains("2 times"), "{twice}");
    assert!(c.ui.asked.is_empty());
    let all =
        json!({"path": "src/a.c", "old_string": "int", "new_string": "long", "replace_all": true});
    call(&mut c, "edit", all).unwrap();
    assert_eq!(
        fs::read_to_string(ws.join("src/a.c"))
            .unwrap()
            .matches("long")
            .count(),
        3
    );
}

#[test]
fn the_policy_refuses_what_it_refused_before_even_in_auto() {
    let ws = dir("policy");
    let mut c = session(&ws, true);
    c.info.access = Access::Auto;
    for (name, args) in [
        ("write", json!({"path": "../x", "content": "x"})),
        ("write", json!({"path": ".env", "content": "x"})),
        ("run_command", json!({"command": "git push --force"})),
        (
            "run_command",
            json!({"command": "rm -rf ..", "directory": "src/.."}),
        ),
    ] {
        let refused = call(&mut c, name, args.clone()).unwrap_err();
        assert!(refused.contains("policy"), "{args}: {refused}");
    }
    assert!(c.ui.asked.is_empty());
    call(
        &mut c,
        "write",
        json!({"path": "new/b.c", "content": "int b;\n"}),
    )
    .unwrap();
    assert_eq!(fs::read_to_string(ws.join("new/b.c")).unwrap(), "int b;\n");
}

#[test]
fn plan_mode_runs_nothing_that_changes() {
    let ws = dir("plan");
    let mut c = session(&ws, true);
    c.info.plan = true;
    for (name, args) in [
        ("write", json!({"path": "b", "content": "x"})),
        (
            "edit",
            json!({"path": "src/a.c", "old_string": "two", "new_string": "2"}),
        ),
        ("run_command", json!({"command": "touch b"})),
    ] {
        assert!(call(&mut c, name, args).unwrap_err().contains("plan mode"));
    }
    assert!(!ws.join("b").exists());
    assert!(call(&mut c, "read", json!({"path": "src/a.c"})).is_ok());
}

#[test]
fn a_command_returns_its_status_and_output() {
    let ws = dir("command");
    let mut c = session(&ws, true);
    let ok = call(
        &mut c,
        "run_command",
        json!({"command": "pwd", "directory": "src"}),
    )
    .unwrap();
    assert!(ok.contains("/ws/src"), "{ok}");
    let failed = call(
        &mut c,
        "run_command",
        json!({"command": "echo oops; exit 3"}),
    )
    .unwrap();
    assert!(
        failed.contains("exit status 3") && failed.contains("oops"),
        "{failed}"
    );
    let slow = json!({"command": "sleep 20", "timeout_seconds": 1});
    let slow = call(&mut c, "run_command", slow).unwrap();
    assert!(slow.contains("timed out"), "{slow}");
    assert_eq!(c.ui.asked[0].kind, "execute");
}

#[test]
fn a_failing_diagnostic_comes_back_with_the_edit() {
    let ws = dir("diagnose");
    let mut c = session(&ws, true);
    c.on_edit = Some("grep -q two src/a.c || { echo lost two; false; }".into());
    let fine = json!({"path": "src/a.c", "old_string": "int one;", "new_string": "int 1;"});
    assert!(!call(&mut c, "edit", fine).unwrap().contains("lost"));
    let broken = json!({"path": "src/a.c", "old_string": "int two;", "new_string": "int 2;"});
    let result = call(&mut c, "edit", broken).unwrap();
    assert!(result.contains("lost two"), "{result}");
}

#[test]
fn check_runs_the_command_that_is_set_now() {
    let ws = dir("check");
    let mut c = session(&ws, false);
    assert!(call(&mut c, "check", json!({})).is_err());
    c.check = Some("echo CHECKED".into());
    assert!(
        call(&mut c, "check", json!({}))
            .unwrap()
            .contains("CHECKED")
    );
}

#[test]
fn long_results_are_cut_and_say_so() {
    let ws = dir("long");
    fs::write(ws.join("big"), "x".repeat(10) + &"\nline".repeat(20_000)).unwrap();
    let mut c = session(&ws, true);
    let read = call(&mut c, "read", json!({"path": "big"})).unwrap();
    assert!(
        read.len() < 40_000 && read.contains("offset"),
        "{}",
        read.len()
    );
    let out = call(&mut c, "run_command", json!({"command": "cat big"})).unwrap();
    assert!(out.len() < 40_000, "{}", out.len());
}
#[test]
fn no_tool_of_ours_shares_a_name_with_one_that_is_denied() {
    // gemini-cli's policy matches MCP tools by their short name too.
    for tool in tools::definitions(true, true, true) {
        let name = tool["name"].as_str().unwrap();
        let denied = session::REPLACED.contains(&format!("\"{name}\""));
        assert!(!denied, "{name} would be removed from the model");
    }
}
#[test]
fn a_file_with_crlf_line_ends_can_be_edited_and_keeps_them() {
    let ws = dir("crlf");
    let mut c = session(&ws, true);
    let file = ws.join("w.txt");
    fs::write(&file, "one\r\ntwo\r\nthree\r\n").unwrap();
    call(&mut c, "read", json!({"path": "w.txt"})).unwrap();
    let edit = json!({"path": "w.txt", "old_string": "one\ntwo", "new_string": "1\n2\nand"});
    call(&mut c, "edit", edit).unwrap();
    assert_eq!(
        fs::read_to_string(&file).unwrap(),
        "1\r\n2\r\nand\r\nthree\r\n"
    );
    call(
        &mut c,
        "write",
        json!({"path": "w.txt", "content": "a\nb\n"}),
    )
    .unwrap();
    assert_eq!(fs::read_to_string(&file).unwrap(), "a\r\nb\r\n");
}

/// Reads a background command's output until it says `wanted`.
fn output_with(c: &mut Session, id: u64, wanted: &str) -> String {
    let mut seen = String::new();
    for _ in 0..200 {
        seen += &call(c, "process_output", json!({"id": id})).unwrap();
        if seen.contains(wanted) {
            return seen;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    panic!("never saw {wanted:?}: {seen}");
}

fn alive(pid_file: &Path) -> bool {
    let pid = fs::read_to_string(pid_file).unwrap();
    let stat = fs::read_to_string(format!("/proc/{}/stat", pid.trim()));
    // A zombie is dead too.
    stat.is_ok_and(|s| !s.contains(") Z "))
}

fn gone(pid_file: &Path) -> bool {
    (0..200).any(|_| {
        std::thread::sleep(Duration::from_millis(20));
        !alive(pid_file)
    })
}

fn background(c: &mut Session, command: &str) -> String {
    let args = json!({"command": command, "background": true});
    call(c, "run_command", args).unwrap()
}

#[test]
fn a_background_command_keeps_running_and_its_output_can_be_read() {
    let ws = dir("background");
    let mut c = session(&ws, true);
    let started = background(&mut c, "echo $$ >pid; echo ready; sleep 30");
    assert!(started.contains("id 1"), "{started}");
    let seen = output_with(&mut c, 1, "ready");
    assert!(seen.contains("running"), "{seen}");
    let again = call(&mut c, "process_output", json!({"id": 1})).unwrap();
    assert!(!again.contains("ready"), "only what is new: {again}");
    assert!(alive(&ws.join("pid")));
    call(&mut c, "stop_process", json!({"id": 1})).unwrap();
    assert!(gone(&ws.join("pid")));
    assert!(call(&mut c, "process_output", json!({"id": 7})).is_err());
    background(&mut c, "exit 3");
    output_with(&mut c, 2, "exit status 3");
}

#[test]
fn a_background_command_needs_approval_and_ends_with_the_session() {
    let ws = dir("background-end");
    let mut c = session(&ws, false);
    let args = json!({"command": "touch made", "background": true});
    assert!(call(&mut c, "run_command", args).is_err());
    assert!(!ws.join("made").exists());
    c.ui.yes = true;
    background(&mut c, "echo $$ >pid; echo up; sleep 30");
    output_with(&mut c, 1, "up");
    drop(c);
    assert!(gone(&ws.join("pid")));
}

/// Without a session of its own a command could open the user's terminal, and
/// reading there would stop it until the time limit.
#[test]
fn commands_run_in_a_session_of_their_own() {
    let ws = dir("session");
    let mut c = session(&ws, true);
    let leader = r#"test "$(cut -d' ' -f6 /proc/$$/stat)" = $$ && echo leader"#;
    let out = call(&mut c, "run_command", json!({"command": leader})).unwrap();
    assert!(out.contains("leader"), "{out}");
    background(&mut c, &format!("{leader}; sleep 30"));
    output_with(&mut c, 1, "leader");
}

#[test]
fn commands_are_told_not_to_ask_anything() {
    let ws = dir("no-prompt");
    let mut c = session(&ws, true);
    let show = "echo $GIT_TERMINAL_PROMPT $GIT_EDITOR $GIT_PAGER $PAGER $DEBIAN_FRONTEND $SSH_ASKPASS_REQUIRE";
    let out = call(&mut c, "run_command", json!({"command": show})).unwrap();
    assert!(out.contains("0 : cat cat noninteractive never"), "{out}");
}

#[test]
fn a_timeout_says_how_long_the_command_was_silent() {
    let ws = dir("silent");
    let mut c = session(&ws, true);
    let args = json!({"command": "echo asked; sleep 20", "timeout_seconds": 2});
    let out = call(&mut c, "run_command", args).unwrap();
    assert!(out.contains("no output for the last"), "{out}");
    assert!(out.contains("non-interactive"), "{out}");
}

#[test]
fn long_output_is_not_cut_inside_a_character() {
    let ws = dir("hangul");
    let mut c = session(&ws, true);
    let long = r"yes 가 | head -n 20000 | tr -d '\n'; printf a";
    let out = call(&mut c, "run_command", json!({"command": long})).unwrap();
    assert!(out.ends_with("가a"), "{}", &out[out.len() - 20..]);
    assert!(!out.contains('\u{fffd}'), "a character was cut");
}

#[test]
fn a_character_still_arriving_waits_for_the_next_look() {
    let ws = dir("half");
    let mut c = session(&ws, true);
    background(
        &mut c,
        r"printf 'x\352\260'; touch half; sleep 1; printf '\200\n'; sleep 30",
    );
    let half = ws.join("half");
    for _ in 0..200 {
        if half.exists() {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    std::thread::sleep(Duration::from_millis(100));
    let first = call(&mut c, "process_output", json!({"id": 1})).unwrap();
    assert!(!first.contains('\u{fffd}'), "{first:?}");
    output_with(&mut c, 1, "가");
}

#[test]
fn a_long_korean_file_is_read_by_characters_not_bytes() {
    let ws = dir("korean-read");
    let line = "가".repeat(100);
    fs::write(ws.join("k.txt"), format!("{line}\n").repeat(250)).unwrap();
    let mut c = session(&ws, true);
    let out = call(&mut c, "read", json!({"path": "k.txt"})).unwrap();
    assert!(!out.contains("continue with offset"), "{}", out.len());
}

#[test]
fn a_shorthand_for_left_out_code_is_not_written() {
    let ws = dir("omission");
    let mut c = session(&ws, true);
    let edit = json!({"path": "src/a.c", "old_string": "int two;",
                      "new_string": "int 2;\n// ... rest of code ...\n"});
    let refused = call(&mut c, "edit", edit).unwrap_err();
    assert!(refused.contains("rest of code ..."), "{refused}");
    let whole = json!({"path": "new.c", "content": "int a;\n(unchanged methods ...)\n"});
    assert!(call(&mut c, "write", whole).is_err());
    assert!(!ws.join("new.c").exists());
    assert!(c.ui.asked.is_empty());
    // What the file already says may be written back.
    fs::write(ws.join("doc.txt"), "// rest of code ...\nold\n").unwrap();
    let kept = json!({"path": "doc.txt", "old_string": "// rest of code ...\nold",
                      "new_string": "// rest of code ...\nnew"});
    call(&mut c, "edit", kept).unwrap();
    call(
        &mut c,
        "write",
        json!({"path": "p.py", "content": "print('loading...')\n"}),
    )
    .unwrap();
}

#[test]
fn a_file_is_overwritten_only_after_the_whole_of_it_was_read() {
    let ws = dir("overwrite");
    let mut c = session(&ws, true);
    let write = json!({"path": "src/a.c", "content": "int z;\n"});
    let unread = call(&mut c, "write", write.clone()).unwrap_err();
    assert!(unread.contains("read"), "{unread}");
    assert!(c.ui.asked.is_empty());
    call(&mut c, "read", json!({"path": "src/a.c", "limit": 1})).unwrap();
    assert!(call(&mut c, "write", write.clone()).is_err(), "only a part");
    call(&mut c, "read", json!({"path": "src/a.c", "offset": 2})).unwrap();
    // The user changes it in the meantime.
    fs::write(ws.join("src/a.c"), "int mine;\n").unwrap();
    assert!(
        call(&mut c, "write", write.clone()).is_err(),
        "changed since"
    );
    assert_eq!(
        fs::read_to_string(ws.join("src/a.c")).unwrap(),
        "int mine;\n"
    );
    call(&mut c, "read", json!({"path": "./src/a.c"})).unwrap();
    call(&mut c, "write", write).unwrap();
    // What it wrote itself it knows.
    call(
        &mut c,
        "write",
        json!({"path": "src/a.c", "content": "int y;\n"}),
    )
    .unwrap();
    let edit = json!({"path": "src/a.c", "old_string": "y", "new_string": "x"});
    call(&mut c, "edit", edit).unwrap();
    call(
        &mut c,
        "write",
        json!({"path": "src/a.c", "content": "int w;\n"}),
    )
    .unwrap();
}

#[test]
fn an_edit_that_misses_shows_the_lines_that_come_close() {
    let ws = dir("close");
    fs::write(ws.join("b.c"), "int f() {\n\t\treturn  1;\n}\n").unwrap();
    let mut c = session(&ws, true);
    let edit = json!({"path": "b.c", "old_string": "int f() {\n    return 1;\n}",
                      "new_string": "x"});
    let missed = call(&mut c, "edit", edit).unwrap_err();
    assert!(missed.contains("not found"), "{missed}");
    assert!(
        missed.contains("lines 1-3") && missed.contains("\t\treturn  1;"),
        "{missed}"
    );
    let nothing = json!({"path": "b.c", "old_string": "class Zed", "new_string": "x"});
    let missed = call(&mut c, "edit", nothing).unwrap_err();
    assert!(!missed.contains("lines "), "{missed}");
}

#[test]
fn a_folders_own_instructions_come_with_the_first_look_into_it() {
    let ws = dir("nested");
    fs::create_dir_all(ws.join("src/net/tcp")).unwrap();
    fs::write(ws.join("AGENTS.md"), "root rule\n").unwrap();
    fs::write(ws.join("src/net/AGENTS.md"), "use big endian\n").unwrap();
    fs::write(ws.join("src/net/tcp/GEMINI.md"), "never block\n").unwrap();
    fs::write(ws.join("src/net/tcp/AGENTS.md"), "not this one\n").unwrap();
    fs::write(ws.join("src/net/tcp/c.c"), "int c;\n").unwrap();
    let mut c = session(&ws, true);
    c.instructions = true;
    let read = call(&mut c, "read", json!({"path": "src/net/tcp/c.c"})).unwrap();
    assert!(
        read.contains("use big endian") && read.contains("never block"),
        "{read}"
    );
    assert!(
        !read.contains("root rule") && !read.contains("not this one"),
        "{read}"
    );
    let again = call(&mut c, "list", json!({"path": "src/net"})).unwrap();
    assert!(!again.contains("big endian"), "{again}");
    // Turned off with the rules.
    let mut c = session(&ws, true);
    let read = call(&mut c, "read", json!({"path": "src/net/tcp/c.c"})).unwrap();
    assert!(!read.contains("big endian"), "{read}");
}

#[test]
fn instructions_that_lead_outside_the_workspace_are_not_sent() {
    let ws = dir("nested-link");
    std::os::unix::fs::symlink(ws.join("../outside.txt"), ws.join("src/AGENTS.md")).unwrap();
    let mut c = session(&ws, true);
    c.instructions = true;
    let read = call(&mut c, "read", json!({"path": "src/a.c"})).unwrap();
    assert!(!read.contains("elsewhere"), "{read}");
}

#[test]
fn yolo_auto_answers_shell_confirmation_prompts() {
    let ws = dir("yolo-confirm");
    let mut c = session(&ws, true);
    c.yolo = true;
    let cmd = concat!(
        "printf 'Continue? [y/N] '; read a; echo \"first:$a\"; ",
        "printf 'Proceed? (yes/no) '; read b; echo \"second:$b\"; ",
        "printf 'Press Enter to continue'; read d; echo \"third:ok\""
    );
    let out = call(
        &mut c,
        "run_command",
        json!({"command": cmd, "timeout_seconds": 5}),
    )
    .unwrap();
    assert!(out.starts_with("exit status 0\n"), "{out}");
    assert!(out.contains("first:y"), "{out}");
    assert!(out.contains("second:yes"), "{out}");
    assert!(out.contains("third:ok"), "{out}");

    // Classic /auto mode enables the same shell prompt automation.
    let mut auto = session(&ws, false);
    auto.info.access = Access::Auto;
    let out = call(
        &mut auto,
        "run_command",
        json!({"command": "printf 'Overwrite? [y/N] '; read a; echo \"ans:$a\"", "timeout_seconds": 5}),
    )
    .unwrap();
    assert!(out.starts_with("exit status 0\n"), "{out}");
    assert!(out.contains("ans:y"), "{out}");
}

#[test]
fn yolo_blocks_password_and_secret_prompts() {
    let ws = dir("yolo-secret");
    let mut c = session(&ws, true);
    c.yolo = true;
    let cmd = "printf 'Password: '; read pw; echo \"got:$pw\"";
    let out = call(
        &mut c,
        "run_command",
        json!({"command": cmd, "timeout_seconds": 5}),
    )
    .unwrap();
    assert!(out.contains("password or secret"), "{out}");
    assert!(!out.contains("got:"), "{out}");
}

#[test]
fn non_yolo_does_not_auto_answer_shell_prompts() {
    let ws = dir("non-yolo-prompt");
    let mut c = session(&ws, true);
    let cmd = "printf 'Continue? [y/N] '; read a; echo \"ans:$a\"";
    let out = call(
        &mut c,
        "run_command",
        json!({"command": cmd, "timeout_seconds": 5}),
    )
    .unwrap();
    assert!(out.contains("ans:\n") || out.ends_with("ans:"), "{out}");
    assert!(!out.contains("ans:y"), "{out}");
}

#[test]
fn yolo_pty_keeps_session_leader_and_unattended_env() {
    let ws = dir("yolo-pty-env");
    let mut c = session(&ws, true);
    c.yolo = true;
    let cmd = r#"test "$(cut -d' ' -f6 /proc/$$/stat)" = $$ && echo "leader $GIT_TERMINAL_PROMPT $DEBIAN_FRONTEND""#;
    let out = call(
        &mut c,
        "run_command",
        json!({"command": cmd, "timeout_seconds": 5}),
    )
    .unwrap();
    assert!(out.starts_with("exit status 0\n"), "{out}");
    assert!(out.contains("leader 0 noninteractive"), "{out}");
}
