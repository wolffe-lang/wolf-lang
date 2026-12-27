//! `[abi.c.import.own]`: a block that C's allocator returns is C's until
//! `c.free`. No region owns it, whichever region is current at the call.
//!
//! The checked machine gave the block to the current region, so a program
//! that kept one past the region's end was reported as undefined behaviour
//! there and ran as a native and as a release program. Each row is one way
//! a region could reach the block; `cargo xtask corpus` runs entries on the
//! native machine only, hence this test.
//!
//! lupin 0.1.64 owns the block the same way (wolf-interp#487). Its answer
//! is pinned for that release alone: the next one answers the rows.

mod lane_exit;

use std::path::{Path, PathBuf};
use std::process::Command;

/// What one machine answered: the verdict, the undefined-behaviour row if
/// there is one, and what the program printed.
#[derive(Debug, PartialEq)]
struct Said {
    verdict: String,
    row: String,
    stdout: String,
}

fn said(verdict: &str, row: &str, stdout: &str) -> Said {
    Said {
        verdict: verdict.into(),
        row: row.into(),
        stdout: stdout.into(),
    }
}

fn program(case: &str) -> PathBuf {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let file = match case {
        "outlives" => root.join("../../corpus/memory/c_block_outlives_region.lu"),
        "after_free" => root.join("../../corpus/memory/c_block_read_after_free.lu"),
        _ => root
            .join("tests/fixtures/c_block")
            .join(case)
            .join("main.lu"),
    };
    assert!(file.is_file(), "no program {}", file.display());
    file
}

/// Runs `case` on each machine and holds it to `want`; lupin 0.1.64 to
/// `lupin_0_1_64`, where that release is known to differ. Every machine
/// runs before the test fails.
fn run(case: &str, machines: &[&str], want: &Said, lupin_0_1_64: Option<&Said>) {
    let file = program(case);
    let lupin = lane_exit::lupin(lane_exit::Scope::Part);
    let mut wrong = Vec::new();
    for &machine in machines.iter().chain(&["lupin"]) {
        let mut cmd = if machine == "lupin" {
            let Some(exe) = &lupin else { continue };
            let mut cmd = Command::new(exe);
            cmd.arg("conform-run");
            cmd
        } else {
            let mut cmd = Command::new(lane_exit::wolf());
            cmd.args(["conform-run", machine]);
            cmd
        };
        let out = cmd
            .arg("--json")
            .arg(&file)
            .output()
            .expect("the machine runs");
        if machine != "lupin" && lane_exit::skipped(&out, machine, case) {
            continue;
        }
        let text = String::from_utf8_lossy(&out.stdout);
        let rec: serde_json::Value = text
            .lines()
            .rev()
            .find_map(|l| serde_json::from_str(l.trim()).ok())
            .unwrap_or_else(|| panic!("{case} on {machine}: no record in {out:?}"));
        let field = |k: &str| rec[k].as_str().unwrap_or_default().to_string();
        let got = Said {
            verdict: field("verdict"),
            row: field("x-ub-row"),
            stdout: field("stdout_inline"),
        };
        eprintln!("c_block: {case} on {machine}: {got:?}");
        let want = match lupin_0_1_64 {
            Some(pin) if machine == "lupin" && field("impl_version") == "0.1.64" => pin,
            _ => want,
        };
        if got != *want {
            wrong.push(format!(
                "differs: {case} on {machine}: {got:?}, not {want:?}"
            ));
        }
    }
    for w in &wrong {
        eprintln!("{w}");
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

const COMPILED_TOO: &[&str] = &["--checked", "--native", "--release"];
/// For a program with undefined behaviour: a compiled one may do anything.
const CHECKED: &[&str] = &["--checked"];

#[test]
fn a_block_outlives_the_region_it_was_asked_for_in() {
    let p4 = said("ub(mem.ub)", "P4", "");
    run(
        "outlives",
        COMPILED_TOO,
        &said("exit(0)", "", "0 7\n"),
        Some(&p4),
    );
}

#[test]
fn so_does_the_pointer_itself() {
    let p4 = said("ub(mem.ub)", "P4", "");
    run(
        "pointer",
        COMPILED_TOO,
        &said("exit(0)", "", "3 7\n"),
        Some(&p4),
    );
}

#[test]
fn a_library_keeps_one_block_over_its_callers_regions() {
    let p4 = said("ub(mem.ub)", "P4", "");
    run(
        "library",
        COMPILED_TOO,
        &said("exit(0)", "", "1 2 3\n"),
        Some(&p4),
    );
}

#[test]
fn a_freeze_leaves_the_block_writable() {
    let p2 = said("ub(mem.ub)", "P2", "");
    run(
        "freeze",
        COMPILED_TOO,
        &said("exit(0)", "", "9\n"),
        Some(&p2),
    );
}

#[test]
fn no_ledger_counts_the_block() {
    let want = said("exit(0)", "", "C block 0, list counted true\n");
    run("ledger", COMPILED_TOO, &want, None);
}

#[test]
fn no_cap_bounds_the_block() {
    run(
        "cap",
        COMPILED_TOO,
        &said("exit(0)", "", "within the cap\n"),
        None,
    );
}

#[test]
fn a_block_outlives_the_proc_that_asked_for_it() {
    let p4 = said("ub(mem.ub)", "P4", "");
    run(
        "proc",
        COMPILED_TOO,
        &said("exit(0)", "", "0 5\n"),
        Some(&p4),
    );
}

/// The control: freeing the block still ends it.
#[test]
fn a_freed_block_is_dead_in_a_region_too() {
    run("after_free", CHECKED, &said("ub(mem.ub)", "P1", ""), None);
}

/// The control: a region's own memory still ends with the region.
#[test]
fn a_regions_own_memory_ends_with_it() {
    run("own", CHECKED, &said("ub(mem.ub)", "P4", ""), None);
}
