//! wolf-lang#1568: `lane_exit::lupin` and `lane_exit::absent`, the two ways
//! a driver test may do less than it says. Each says so where cargo does
//! not capture it, and writes one ledger line for every time.
//!
//! The rows run copies of this binary with an environment of their own, one
//! child test each, and read what the copy printed and wrote. The children
//! do nothing in a plain run. The reader is held by `xtask`'s
//! `skip_ledger.rs`; the lines below are the shape both sides hold.

mod lane_exit;

use lane_exit::Scope;
use std::path::{Path, PathBuf};
use std::process::Command;

struct Ran {
    ok: bool,
    out: String,
    err: String,
    ledger: Vec<String>,
}

fn scratch(name: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("skip-lanes-{name}"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// The child test `child` in a copy of this binary, as cargo runs a passing
/// test: its output is captured unless it goes round the harness.
fn child(name: &str, child: &str, env: &[(&str, &str)]) -> Ran {
    let dir = scratch(name);
    let mut c = Command::new(std::env::current_exe().unwrap());
    c.args([child, "--exact", "--test-threads=1"])
        .env_remove("WOLF_PAIRING_REQUIRE_SIBLING")
        .env("CHILD_OF_SKIP_LANES", "1")
        .env("LUPIN", dir.join("no-such-lupin"))
        .env("WOLF_TEST_LEDGER", &dir);
    for (k, v) in env {
        c.env(k, v);
    }
    let o = c.output().unwrap();
    let mut ledger = Vec::new();
    for e in std::fs::read_dir(&dir).unwrap() {
        let p = e.unwrap().path();
        if p.extension().is_some_and(|x| x == "tsv") {
            let text = std::fs::read_to_string(p).unwrap();
            ledger.extend(text.lines().map(str::to_owned));
        }
    }
    Ran {
        ok: o.status.success(),
        out: String::from_utf8_lossy(&o.stdout).into_owned(),
        err: String::from_utf8_lossy(&o.stderr).into_owned(),
        ledger,
    }
}

fn is_child() -> bool {
    std::env::var_os("CHILD_OF_SKIP_LANES").is_some()
}

#[test]
fn child_asks_for_the_interpreter() {
    if is_child() {
        let found = lane_exit::lupin(Scope::Whole);
        println!("CHILD found={found:?}");
    }
}

#[test]
fn child_asks_three_times() {
    if is_child() {
        for _ in 0..3 {
            let _ = lane_exit::lupin(Scope::Part);
        }
    }
}

#[test]
fn child_lacks_a_tool() {
    if is_child() {
        lane_exit::absent(Scope::Part, "strace", "no strace on\nPATH");
    }
}

#[test]
fn a_missing_interpreter_is_said_past_the_capture_and_written_down() {
    let r = child("missing", "child_asks_for_the_interpreter", &[]);
    assert!(r.ok, "{}\n{}", r.out, r.err);
    assert!(
        r.err
            .contains("wolf-lanes: SKIP lupin (no sibling interpreter"),
        "a passing test's skip must reach the log: {:?}",
        r.err
    );
    assert!(
        r.err.contains("in child_asks_for_the_interpreter"),
        "{}",
        r.err
    );
    let f: Vec<&str> = r.ledger[0].split('\t').collect();
    assert_eq!(r.ledger.len(), 1, "{:?}", r.ledger);
    assert_eq!(f.len(), 6, "{f:?}");
    assert_eq!(f[..3], ["skip", "whole", "lupin"]);
    assert!(f[3].starts_with("no sibling interpreter"), "{f:?}");
    assert_eq!(f[4], "child_asks_for_the_interpreter");
    assert!(f[5].contains("skip_lanes.rs:"), "where it asked: {f:?}");
}

/// The hosted jobs fetch an interpreter and set this, so a broken fetch is
/// a failed test and never a skip.
#[test]
fn a_required_interpreter_that_is_missing_fails_the_test() {
    let r = child(
        "required",
        "child_asks_for_the_interpreter",
        &[("WOLF_PAIRING_REQUIRE_SIBLING", "1")],
    );
    assert!(!r.ok, "{}\n{}", r.out, r.err);
    assert!(
        r.out.contains("WOLF_PAIRING_REQUIRE_SIBLING") && r.out.contains("no-such-lupin"),
        "it names the variable and where it looked: {}",
        r.out
    );
    assert!(r.ledger.is_empty(), "{:?}", r.ledger);
}

#[test]
fn an_interpreter_that_is_there_is_counted_as_run() {
    // Any file will do: the helper finds it and does not run it.
    let exe = std::env::current_exe().unwrap();
    let r = child(
        "found",
        "child_asks_for_the_interpreter",
        &[("LUPIN", exe.to_str().unwrap())],
    );
    assert!(r.ok, "{}\n{}", r.out, r.err);
    assert!(!r.err.contains("wolf-lanes: SKIP"), "{}", r.err);
    assert_eq!(r.ledger.len(), 1, "{:?}", r.ledger);
    assert!(
        r.ledger[0].starts_with("row\tlupin\tran\t-\tchild_asks_for_the_interpreter\t"),
        "{:?}",
        r.ledger
    );
}

/// The ledger has every skip; the log says each test's need once.
#[test]
fn the_log_says_it_once_and_the_ledger_every_time() {
    let r = child("thrice", "child_asks_three_times", &[]);
    assert!(r.ok, "{}\n{}", r.out, r.err);
    assert_eq!(r.err.matches("wolf-lanes: SKIP").count(), 1, "{}", r.err);
    assert_eq!(r.ledger.len(), 3, "{:?}", r.ledger);
    assert!(
        r.ledger
            .iter()
            .all(|l| l.starts_with("skip\tpart\tlupin\t")),
        "{:?}",
        r.ledger
    );
}

#[test]
fn any_other_need_is_said_and_written_the_same_way() {
    let r = child("tool", "child_lacks_a_tool", &[]);
    assert!(r.ok, "{}\n{}", r.out, r.err);
    assert!(
        r.err
            .contains("wolf-lanes: SKIP strace (no strace on PATH) in child_lacks_a_tool"),
        "{}",
        r.err
    );
    assert_eq!(r.ledger.len(), 1, "{:?}", r.ledger);
    assert!(
        r.ledger[0].starts_with("skip\tpart\tstrace\tno strace on PATH\tchild_lacks_a_tool\t"),
        "{:?}",
        r.ledger
    );
}
