//! wolf-lang#1519: what a task captured outlives the scope it runs in.
//!
//! A task runs until its scope joins (`[conc.task.join]`), so a region that
//! closes inside the scope may hold nothing the task still reads
//! (`[mem.region.escape]`, E1010). Before the refusal, native and release read
//! the next region's bytes and the checked machine the freed ones. The rows
//! reach the closing region by each way a program has: directly, through
//! `copy` of a string, through a function that was handed the scope, from
//! inside another task, through a region value and through a second name of the
//! scope.
//!
//! The controls are the sound neighbours. One of them ends the region inside
//! the scope and is still accepted: the spawner sends it to the task that reads
//! its list, and the task owns it from then on.
//!
//! Every program orders its tasks with channels, so a wrong answer is the same
//! one on each run.

mod lane_exit;

use std::path::{Path, PathBuf};
use std::process::Command;

const MACHINES: [&str; 3] = ["--checked", "--native", "--release"];

#[derive(Debug, PartialEq)]
struct Answer {
    verdict: String,
    stdout: String,
}

fn fixture(name: &str) -> PathBuf {
    let p = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/task_capture")
        .join(name)
        .join("main.lu");
    assert!(p.exists(), "fixture missing: {}", p.display());
    p
}

/// One machine's answer; `None` where the host cannot run a compiled tier.
fn answer(entry: &Path, machine: &str) -> Option<Answer> {
    let out = Command::new(lane_exit::wolf())
        .arg("conform-run")
        .arg(entry)
        .arg(machine)
        .arg("--json")
        .output()
        .expect("wolf runs");
    if lane_exit::skipped(&out, machine, &format!("wolf {machine}")) && machine != "--checked" {
        return None;
    }
    let rec: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
        panic!(
            "{machine} on {}: {e}\n{}",
            entry.display(),
            String::from_utf8_lossy(&out.stderr)
        )
    });
    Some(Answer {
        verdict: rec["verdict"].as_str().unwrap_or("").to_string(),
        stdout: rec["stdout_inline"].as_str().unwrap_or("").to_string(),
    })
}

/// Every machine is asked before any is judged, so a red row names them all.
fn answers(name: &str) -> Vec<(&'static str, Answer)> {
    let entry = fixture(name);
    let all: Vec<_> = MACHINES
        .into_iter()
        .filter_map(|m| answer(&entry, m).map(|a| (m, a)))
        .collect();
    assert!(
        all.iter().any(|(m, _)| *m == "--checked"),
        "{name}: the checked machine always runs"
    );
    all
}

fn refused(name: &str, code: &str) {
    let all = answers(name);
    let want = format!("fail({code})");
    assert!(
        all.iter().all(|(_, a)| a.verdict == want),
        "{name}: every machine must answer {want}: {all:?}"
    );
}

fn runs(name: &str, stdout: &str) {
    let all = answers(name);
    assert!(
        all.iter()
            .all(|(_, a)| a.verdict == "exit(0)" && a.stdout == stdout),
        "{name}: every machine must print {stdout:?}: {all:?}"
    );
}

#[test]
fn a_captured_list_outlives_the_scope_of_its_task() {
    refused("region_list", "E1010");
}

#[test]
fn a_captured_string_outlives_the_scope_of_its_task() {
    refused("region_str", "E1010");
}

/// The binding lives long enough; the bytes it shares do not.
#[test]
fn a_captured_copy_of_a_string_outlives_the_scope_of_its_task() {
    refused("region_str_copy", "E1010");
}

#[test]
fn a_list_handed_to_a_helper_that_spawns_outlives_the_scope() {
    refused("helper_argument", "E1010");
}

#[test]
fn a_helper_s_region_outlives_the_scope_it_was_handed() {
    refused("helper_region", "E1010");
}

/// No argument carries the list: the helper builds it in its caller's region.
#[test]
fn what_a_helper_builds_and_spawns_with_outlives_the_scope() {
    refused("helper_builds", "E1010");
}

#[test]
fn a_task_s_region_outlives_the_scope_it_spawns_into() {
    refused("nested_task", "E1010");
}

#[test]
fn a_region_value_outlives_the_scope_of_its_task() {
    refused("region_value", "E1010");
    refused("region_moved", "E1010");
}

#[test]
fn a_second_name_of_the_scope_changes_nothing() {
    refused("renamed_handle", "E1010");
    runs("renamed_handle_outside", "7000\n");
}

#[test]
fn a_list_a_helper_builds_outside_any_region_runs() {
    runs("helper_outside_region", "2\n21\n");
}

#[test]
fn a_region_sent_to_the_task_that_reads_it_runs() {
    runs("region_sent_to_task", "42\n");
}

#[test]
fn numbers_literals_and_channels_from_the_region_run() {
    runs("region_scalar", "23\n");
}

#[test]
fn a_capture_from_a_region_around_the_scope_runs() {
    runs("region_outside", "7000\n");
}

#[test]
fn a_string_built_again_outside_the_region_runs() {
    runs("region_str_fresh", "200\ntrue\n");
}

#[test]
fn a_list_built_each_turn_and_captured_runs() {
    runs("spawn_in_loop", "280\n");
}
