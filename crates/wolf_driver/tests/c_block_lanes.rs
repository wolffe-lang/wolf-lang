//! `[abi.c.import.own]`: memory that C allocates is C's. No region owns it,
//! whichever region is current at the call. A pointer that C returns into
//! memory a region owns is a pointer into that region's memory.
//!
//! The checked machine gave the block to the current region, so a program
//! that kept one past the region's end was reported as undefined behaviour
//! there and ran as a native and as a release program. Each row is one way
//! a region could reach the block; `cargo xtask corpus` runs entries on the
//! native machine only, hence this test.
//!
//! lupin 0.1.64 gave the block to the region too (wolf-interp#487). Its
//! answer is pinned for that release alone: 0.1.65 answers the rows, but for
//! the two that use what `memset` returns, which it has no value for.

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

/// What lupin is held to on a row.
enum Lupin {
    /// The row's own answer.
    Same,
    /// This answer from 0.1.64, and the row's own from any other release.
    Pinned(Said),
    /// A refusal that says one of these, or the row's own answer.
    Refuses(&'static [&'static str]),
}

/// The program reaches a region's own memory through `r as *u8`, a cast that
/// lupin 0.1.64 does not have.
const REGION_CAST: Lupin = Lupin::Refuses(&[NO_CAST]);
const NO_CAST: &str = "a `*T` cast takes a raw pointer or an integer address";

/// The program also uses the pointer that `memset` answers. lupin 0.1.65 has
/// the cast, but its `memset` answers `()`, and it refuses the use by name.
const MEMSET_ANSWER: Lupin = Lupin::Refuses(&[
    NO_CAST,
    "`borrow r from ptr` launders a *raw pointer*, got ()",
    "() cannot be indexed by i32",
]);

fn program(case: &str) -> PathBuf {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let file = match case {
        "outlives" => root.join("../../corpus/memory/c_block_outlives_region.lu"),
        "after_free" => root.join("../../corpus/memory/c_block_read_after_free.lu"),
        "wide_writes" => root.join("../wolf_mem/tests/fixtures/wide_c_blocks/main.lu"),
        _ => root
            .join("tests/fixtures/c_block")
            .join(case)
            .join("main.lu"),
    };
    assert!(file.is_file(), "no program {}", file.display());
    file
}

/// Runs `case` on each machine and holds it to `want`, and lupin to
/// `lupin_says`. Every machine runs before the test fails.
fn run(case: &str, machines: &[&str], want: &Said, lupin_says: &Lupin) {
    let file = program(case);
    let lupin = lane_exit::lupin(lane_exit::Scope::Part);
    let mut wrong = Vec::new();
    // lupin runs beside the checked machine: both read the source.
    let beside: &[&str] = if machines.contains(&"--checked") {
        &["lupin"]
    } else {
        &[]
    };
    for &machine in machines.iter().chain(beside) {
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
        if machine == "lupin"
            && got.verdict == "unsupported"
            && matches!(lupin_says, Lupin::Refuses(why) if why.iter().any(|w| field("x-unsupported").contains(w)))
        {
            continue;
        }
        let want = match lupin_says {
            Lupin::Pinned(pin) if machine == "lupin" && field("impl_version") == "0.1.64" => pin,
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
const COMPILED: &[&str] = &["--native", "--release"];
/// For a program with undefined behaviour, where a compiled one may do
/// anything, and for one the compiled tiers refuse.
const CHECKED: &[&str] = &["--checked"];

/// Two live blocks of 200,000 bytes. Nothing writes to the second one, so it
/// still reads 0. lupin 0.1.64 finds no block at an address that far into the
/// first (wolf-interp#497).
#[test]
fn writes_to_one_wide_block_leave_the_next_alone() {
    run(
        "wide_writes",
        COMPILED_TOO,
        &said("exit(0)", "", "0\n"),
        &Lupin::Pinned(said("ub(mem.ub)", "L2", "")),
    );
}

#[test]
fn a_second_wide_block_round_trips_without_aliasing_the_first() {
    run(
        "wide_round_trip",
        COMPILED_TOO,
        &said("exit(0)", "", "1 0\n"),
        &Lupin::Same,
    );
}

#[test]
fn a_block_outlives_the_region_it_was_asked_for_in() {
    let p4 = said("ub(mem.ub)", "P4", "");
    run(
        "outlives",
        COMPILED_TOO,
        &said("exit(0)", "", "0 7\n"),
        &Lupin::Pinned(p4),
    );
}

#[test]
fn so_does_the_pointer_itself() {
    let p4 = said("ub(mem.ub)", "P4", "");
    run(
        "pointer",
        COMPILED_TOO,
        &said("exit(0)", "", "3 7\n"),
        &Lupin::Pinned(p4),
    );
}

#[test]
fn a_library_keeps_one_block_over_its_callers_regions() {
    let p4 = said("ub(mem.ub)", "P4", "");
    run(
        "library",
        COMPILED_TOO,
        &said("exit(0)", "", "1 2 3\n"),
        &Lupin::Pinned(p4),
    );
}

#[test]
fn a_freeze_leaves_the_block_writable() {
    let p2 = said("ub(mem.ub)", "P2", "");
    run(
        "freeze",
        COMPILED_TOO,
        &said("exit(0)", "", "9\n"),
        &Lupin::Pinned(p2),
    );
}

#[test]
fn no_ledger_counts_the_block() {
    let want = said("exit(0)", "", "C block 0, list counted true\n");
    run("ledger", COMPILED_TOO, &want, &Lupin::Same);
}

#[test]
fn no_cap_bounds_the_block() {
    run(
        "cap",
        COMPILED_TOO,
        &said("exit(0)", "", "within the cap\n"),
        &Lupin::Same,
    );
}

#[test]
fn a_block_outlives_the_proc_that_asked_for_it() {
    let p4 = said("ub(mem.ub)", "P4", "");
    run(
        "proc",
        COMPILED_TOO,
        &said("exit(0)", "", "0 5\n"),
        &Lupin::Pinned(p4),
    );
}

/// The block is in no region, so the door's claim is false (`[mem.unsafe.door]`).
/// The compiled programs refuse the borrow by name, whatever it names.
#[test]
fn a_borrow_from_the_block_claims_what_is_false() {
    let accepted = said("exit(0)", "", "borrowed\n");
    run(
        "borrow",
        CHECKED,
        &said("ub(mem.ub)", "P6", ""),
        &Lupin::Pinned(accepted),
    );
}

/// The same for any C function, not `malloc` and `calloc` alone. The checked
/// machine and lupin refuse one they do not model, by name.
#[test]
fn a_declared_functions_block_is_cs_too() {
    run(
        "declared",
        COMPILED,
        &said("exit(0)", "", "3 7\n"),
        &Lupin::Same,
    );
    run(
        "declared",
        CHECKED,
        &said("unsupported", "", ""),
        &Lupin::Same,
    );
}

/// A returned pointer into a region's memory is into that region's memory.
#[test]
fn a_pointer_c_returns_keeps_the_owner_of_what_it_points_into() {
    run(
        "returned",
        CHECKED,
        &said("exit(0)", "", "10\n"),
        &MEMSET_ANSWER,
    );
    run(
        "returned_dead",
        CHECKED,
        &said("ub(mem.ub)", "P4", ""),
        &MEMSET_ANSWER,
    );
}

/// The control: freeing the block still ends it.
#[test]
fn a_freed_block_is_dead_in_a_region_too() {
    run(
        "after_free",
        CHECKED,
        &said("ub(mem.ub)", "P1", ""),
        &Lupin::Same,
    );
}

/// The control: a region's own memory still ends with the region.
#[test]
fn a_regions_own_memory_ends_with_it() {
    run("own", CHECKED, &said("ub(mem.ub)", "P4", ""), &REGION_CAST);
}
