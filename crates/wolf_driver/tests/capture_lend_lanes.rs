//! wolf-lang#1520, wolf-lang#1551: what a closure captured stays lent to
//! whoever may still call it.
//!
//! - A task may run until its scope joins, so a list it captured is not
//!   written, moved or lent `mut` before then (`[conc.task.spawn]`).
//! - A closure is a copy of what it captured (`[type.fn.value]`), so a captured
//!   place is not written while the closure is needed under any name, by the
//!   answer of a call it was passed to, or by the receiver it was sent to.
//!
//! Both are E1002 on every machine. Before, the machines printed the later
//! value, and did not always agree. Reading stays legal throughout.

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
        .join("tests/fixtures/capture_lend")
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
fn a_list_a_task_reads_is_not_changed() {
    refused("write_after_spawn", "E1002");
    refused("push_after_spawn", "E1002");
    refused("map_write_after_spawn", "E1002");
    refused("write_after_named_spawn", "E1002");
}

#[test]
fn a_list_a_task_reads_is_not_given_away() {
    refused("give_away_after_spawn", "E1002");
    refused("lend_mut_after_spawn", "E1002");
}

/// The helper returns while its task runs; its signature decides.
#[test]
fn a_list_lent_to_a_helper_that_spawns_is_not_changed() {
    refused("write_after_helper", "E1002");
}

/// Every way out of a scope joins it, and a loop comes back to the write.
#[test]
fn the_join_ends_the_loan_on_every_path() {
    refused("write_on_an_exit", "E1002");
    refused("write_before_spawn_in_loop", "E1002");
}

#[test]
fn after_the_join_the_list_is_free() {
    runs("write_after_join", "1\n");
    runs("many_lends", "70\n");
}

#[test]
fn what_a_task_owns_may_change_outside() {
    runs("spawn_copy", "1\n");
    runs("number_after_spawn", "7\n");
}

#[test]
fn a_sent_closure_keeps_its_captures_lent() {
    refused("sent_closure", "E1002");
    refused("sent_literal", "E1002");
}

#[test]
fn a_second_name_keeps_the_captures_lent() {
    refused("rebound_closure", "E1002");
    refused("reassigned_closure", "E1002");
}

#[test]
fn the_answer_of_a_call_keeps_the_captures_lent() {
    refused("passed_closure", "E1002");
    refused("passed_literal", "E1002");
}

#[test]
fn a_closure_nobody_writes_under_runs() {
    runs("sent_closure_copy", "sent 99 got 1\n");
    runs("sent_closure_read", "1\n");
    runs("last_call_then_write", "2 99\n");
}
