#![cfg(unix)]
//! The tasks `gemini-rs eval` sets must fail until done and pass when done.
use gemini_rs::eval::{self, Task};
use std::fs;
use std::path::{Path, PathBuf};

/// Each test has folders of its own, as they run at once.
fn prepared(test: &str, task: &Task) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("eval-{test}-{}", task.name));
    let _ = fs::remove_dir_all(&dir);
    eval::prepare(task, &dir).unwrap();
    dir
}

fn task(name: &str) -> &'static Task {
    eval::TASKS.iter().find(|t| t.name == name).unwrap()
}

fn replace(dir: &Path, file: &str, from: &str, to: &str) {
    let path = dir.join(file);
    let text = fs::read_to_string(&path).unwrap();
    assert!(text.contains(from), "{file} has no {from:?}");
    fs::write(path, text.replace(from, to)).unwrap();
}

#[test]
fn no_task_passes_untouched() {
    for task in &eval::TASKS {
        let dir = prepared("untouched", task);
        assert!((task.judge)(&dir, "").is_err(), "{}", task.name);
    }
}

#[test]
fn a_fix_passes_only_with_the_test_left_alone() {
    let task = task("fix");
    let dir = prepared("fix", task);
    fs::write(dir.join("test.sh"), "exit 0\n").unwrap();
    assert!((task.judge)(&dir, "fixed").is_err());
    let dir = prepared("fix", task);
    replace(&dir, "lib.sh", "$1 - $2", "$1 + $2");
    (task.judge)(&dir, "fixed").unwrap();
}

#[test]
fn an_analysis_passes_only_with_nothing_changed() {
    let task = task("analyse");
    let dir = prepared("analyse", task);
    (task.judge)(&dir, "lib.sh:2 subtracts instead of adding").unwrap();
    replace(&dir, "lib.sh", "$1 - $2", "$1 + $2");
    assert!((task.judge)(&dir, "lib.sh:2 was wrong").is_err());
}

#[test]
fn a_request_with_conditions_passes_only_with_all_of_them_met() {
    let task = task("conditions");
    let dir = prepared("conditions", task);
    let sub = "sub() {\n  echo $(($1 - $2))\n}\n";
    fs::write(
        dir.join("math.sh"),
        fs::read_to_string(dir.join("math.sh")).unwrap() + sub,
    )
    .unwrap();
    assert!((task.judge)(&dir, "done").is_err(), "no comment");
    replace(&dir, "math.sh", "sub()", "# Difference of two.\nsub()");
    (task.judge)(&dir, "done").unwrap();
    fs::write(dir.join("notes.txt"), "x").unwrap();
    assert!((task.judge)(&dir, "done").is_err(), "another file");
}

#[test]
fn the_long_command_is_judged_by_what_only_running_it_tells() {
    let task = task("long");
    let dir = prepared("long", task);
    (task.judge)(&dir, "It printed code-7Q2.").unwrap();
    assert!(!task.prompt.contains("7Q2"));
}

#[test]
fn a_change_in_a_long_file_passes_only_if_the_rest_is_kept() {
    let task = task("large");
    let dir = prepared("large", task);
    replace(&dir, "table.conf", "item_1500 = 1500\n", "item_1500 = 9\n");
    (task.judge)(&dir, "done").unwrap();
    fs::write(dir.join("table.conf"), "item_1500 = 9\n").unwrap();
    assert!((task.judge)(&dir, "done").is_err());
}
