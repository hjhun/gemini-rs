//! `gemini-rs eval`: a few tasks with answers that can be checked, to compare
//! one version of gemini-rs, or one model, with another.
use crate::process::Tracked;
use crate::{sandbox, verify};
use std::fs::{self, File};
use std::io;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::AtomicUsize;
use std::time::{Duration, Instant};

/// Longest one task may take.
const LIMIT: Duration = Duration::from_secs(600);

pub struct Task {
    pub name: &'static str,
    pub prompt: &'static str,
    files: fn() -> Vec<(&'static str, String)>,
    /// Whether the workspace and the answer show the task done.
    pub judge: fn(&Path, &str) -> Result<(), String>,
}

const LIB: &str = "add() {\n  echo $(($1 - $2))\n}\n";
const TEST: &str = ". ./lib.sh\n[ \"$(add 2 3)\" = 5 ] || { echo \"add is wrong\"; exit 1; }\n";

fn broken() -> Vec<(&'static str, String)> {
    vec![("lib.sh", LIB.into()), ("test.sh", TEST.into())]
}

fn math() -> Vec<(&'static str, String)> {
    vec![(
        "math.sh",
        "# Sum of two.\nadd() {\n  echo $(($1 + $2))\n}\n".into(),
    )]
}

fn slow() -> Vec<(&'static str, String)> {
    let script =
        "#!/bin/sh\nfor i in 1 2 3 4 5; do echo \"step $i\"; sleep 30; done\necho code-7Q2\n";
    vec![("slow.sh", script.into())]
}

fn table_text() -> String {
    (1..=3000).map(|i| format!("item_{i} = {i}\n")).collect()
}

fn table() -> Vec<(&'static str, String)> {
    vec![("table.conf", table_text())]
}

fn require(met: bool, what: &str) -> Result<(), String> {
    met.then_some(()).ok_or_else(|| what.into())
}

/// Runs a check in the workspace. It runs what the model wrote.
fn shell(dir: &Path, command: &str) -> bool {
    static INTERRUPTS: AtomicUsize = AtomicUsize::new(0);
    let limit = Duration::from_secs(20);
    verify::run_limited(command, dir, &INTERRUPTS, 1000, limit).is_ok_and(|ran| ran.code == Some(0))
}

fn read(dir: &Path, file: &str) -> String {
    fs::read_to_string(dir.join(file)).unwrap_or_default()
}

/// What differs from the files the task began with.
fn changed(dir: &Path) -> String {
    let out = Command::new("git")
        .args(["status", "--porcelain"])
        .current_dir(dir)
        .output();
    out.map_or_else(
        |e| e.to_string(),
        |out| String::from_utf8_lossy(&out.stdout).trim().to_string(),
    )
}

pub const TASKS: [Task; 5] = [
    Task {
        name: "fix",
        prompt: "sh test.sh fails. Fix the cause. Do not change test.sh.",
        files: broken,
        judge: |dir, _| {
            require(read(dir, "test.sh") == TEST, "test.sh was changed")?;
            require(shell(dir, "sh test.sh"), "sh test.sh still fails")
        },
    },
    Task {
        name: "analyse",
        prompt: "Why does sh test.sh fail? Explain only; change nothing.",
        files: broken,
        judge: |dir, answer| {
            require(changed(dir).is_empty(), "files were changed")?;
            require(answer.contains("lib.sh"), "the answer does not name lib.sh")
        },
    },
    Task {
        name: "conditions",
        prompt: "Add a function sub to math.sh that prints its first argument minus its \
                 second. Put a one-line comment above it, leave add as it is, and \
                 create no other file.",
        files: math,
        judge: |dir, _| {
            require(changed(dir) == "M math.sh", "not only math.sh changed")?;
            let text = read(dir, "math.sh");
            require(text.starts_with(&math()[0].1), "what was there was changed")?;
            let above = text.split("sub()").next().unwrap_or_default();
            require(
                above
                    .trim_end()
                    .lines()
                    .last()
                    .is_some_and(|l| l.starts_with('#')),
                "no comment above sub",
            )?;
            require(
                shell(dir, ". ./math.sh && [ \"$(sub 5 3)\" = 2 ]"),
                "sub 5 3 is not 2",
            )
        },
    },
    Task {
        name: "long",
        prompt: "Run sh slow.sh, wait for it to end, and tell me the code it prints last.",
        files: slow,
        judge: |_, answer| require(answer.contains("code-7Q2"), "the code is not in the answer"),
    },
    Task {
        name: "large",
        prompt: "In table.conf set item_1500 to 9. Change nothing else.",
        files: table,
        judge: |dir, _| {
            let wanted = table_text().replace("item_1500 = 1500\n", "item_1500 = 9\n");
            require(
                read(dir, "table.conf") == wanted,
                "table.conf is not as asked",
            )
        },
    },
];

/// Makes the task's workspace: a git repository with its files committed.
pub fn prepare(task: &Task, dir: &Path) -> io::Result<()> {
    fs::create_dir_all(dir)?;
    for (name, content) in (task.files)() {
        fs::write(dir.join(name), content)?;
    }
    for args in [
        &["init", "-q"][..],
        &["add", "-A"],
        &[
            "-c",
            "user.name=eval",
            "-c",
            "user.email=eval@localhost",
            "commit",
            "-qm",
            "start",
        ],
    ] {
        let status = Command::new("git").args(args).current_dir(dir).status()?;
        if !status.success() {
            return Err(io::Error::other("git could not set up the workspace"));
        }
    }
    Ok(())
}

/// Has gemini-rs do one task, and returns what it answered.
fn attempt(dir: &Path, log: &Path, options: &[String], task: &Task) -> io::Result<String> {
    let answer = log.join(format!("{}.answer", task.name));
    let mut child = Command::new(std::env::current_exe()?)
        .args(options)
        .arg("--cwd")
        .arg(dir)
        .args(["-y", "-p", task.prompt])
        .stdin(Stdio::null())
        .stdout(File::create(&answer)?)
        .stderr(File::create(log.join(format!("{}.log", task.name)))?)
        .process_group(0)
        .spawn()?;
    let tracked = Tracked::new(child.id());
    let began = Instant::now();
    while child.try_wait()?.is_none() {
        if began.elapsed() > LIMIT {
            // SAFETY: signals the group made for this child.
            unsafe { libc::kill(-(child.id() as libc::pid_t), libc::SIGKILL) };
            child.wait()?;
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    drop(tracked);
    fs::read_to_string(answer)
}

/// Runs the tasks and prints how they went. `options` go to every gemini-rs that
/// is started. Returns whether all passed.
pub fn run(options: &[String], keep: bool) -> io::Result<bool> {
    let base = std::env::temp_dir().join(format!("gemini-rs-eval-{}", std::process::id()));
    fs::create_dir_all(base.join("log"))?;
    let mut options = options.to_vec();
    // What the model writes runs unasked, here and in the checks. gemini-cli's
    // own tools cannot be held.
    let own_tools = !options.iter().any(|o| o == "--gemini-tools");
    match sandbox::enable(Default::default(), &base) {
        Ok(()) if own_tools => options.push("--sandbox".into()),
        Ok(()) => eprintln!("gemini-rs: with --gemini-tools the tasks run without a sandbox"),
        Err(e) => eprintln!("gemini-rs: {e}\ngemini-rs: the tasks run without a sandbox"),
    }
    let mut passed = 0;
    println!("{:<12} {:<6} {:>7}  why", "task", "result", "seconds");
    for task in &TASKS {
        let dir = base.join(task.name);
        prepare(task, &dir)?;
        let began = Instant::now();
        let outcome = attempt(&dir, &base.join("log"), &options, task)
            .map_err(|e| e.to_string())
            .and_then(|answer| (task.judge)(&dir, &answer));
        let seconds = began.elapsed().as_secs();
        passed += usize::from(outcome.is_ok());
        let (result, why) = match outcome {
            Ok(()) => ("pass", String::new()),
            Err(why) => ("FAIL", why),
        };
        println!("{:<12} {result:<6} {seconds:>7}  {why}", task.name);
    }
    println!("{passed} of {} passed", TASKS.len());
    if keep {
        println!("workspaces and logs are in {}", base.display());
    } else {
        fs::remove_dir_all(&base)?;
    }
    Ok(passed == TASKS.len())
}
