//! `u64_mul_wide` (`[type.wrap.wide]`), both halves of a 64 by 64 bit product,
//! on the checked machine, native and release, and on lupin as the fourth
//! machine (wolf-lang#1666).
//!
//! 1. **The corpus rows**, each held to its own `check:` header. A driver
//!    test beside them because `cargo xtask corpus` runs the native machine
//!    alone.
//! 2. **The sweep**: 100,000 seeded pairs, the low and the high halves folded
//!    into a digest each, one line per 1,000 pairs, compared with this file's
//!    own 128-bit arithmetic and, at the end, with Python's integers.
//!
//! lupin 0.1.64, the release the pairing names today, does not have the
//! function and declines it; it is reported and not held.

mod lane_exit;

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const MACHINES: [&str; 3] = ["--checked", "--native", "--release"];

fn corpus(row: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../corpus")
        .join(row)
}

fn record_of(out: &Output, what: &str) -> serde_json::Value {
    assert!(
        out.status.success(),
        "{what}: {}\n{}",
        out.status,
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout)
        .unwrap_or_else(|e| panic!("{what}: {e}: {}", String::from_utf8_lossy(&out.stdout)))
}

/// Published 0.1.64, at its release commit, does not have the function and
/// declines a program that calls it. What it does run is held, and so is any
/// other build, a later one that still reports 0.1.64 included.
fn without_the_function(record: &serde_json::Value) -> bool {
    record["verdict"] == "unsupported"
        && record["impl_version"] == "0.1.64"
        && record["commit"]
            .as_str()
            .is_some_and(|commit| commit.starts_with("2c8aa5e"))
}

/// Every machine's record for the program at `path`, with the machine's name.
fn records(path: &Path, what: &str) -> Vec<(&'static str, serde_json::Value)> {
    let mut found = Vec::new();
    for machine in MACHINES {
        let out = Command::new(lane_exit::wolf())
            .args(["conform-run", "--json", machine])
            .arg(path)
            .output()
            .expect("run wolf");
        if machine != "--checked" && lane_exit::skipped(&out, machine, machine) {
            continue;
        }
        found.push((machine, record_of(&out, &format!("{machine} {what}"))));
    }
    let Some(lupin) = lane_exit::lupin(lane_exit::Scope::Part) else {
        return found;
    };
    let out = Command::new(lupin)
        .args(["conform-run", "--json"])
        .arg(path)
        .output()
        .expect("run lupin");
    let record = record_of(&out, &format!("lupin {what}"));
    if without_the_function(&record) {
        eprintln!("lupin {what}: 0.1.64 has no `u64_mul_wide`");
    } else {
        eprintln!(
            "lupin {what}: ran {} at {}",
            record["impl_version"], record["commit"]
        );
        found.push(("lupin", record));
    }
    found
}

/// The `stdout="…"` of a row's `check: run(exit=0, …)`.
fn header_stdout(source: &str) -> String {
    let line = source.lines().next().expect("a header");
    let text = line
        .strip_prefix("//! check: run(exit=0, stdout=\"")
        .and_then(|t| t.strip_suffix("\")"))
        .expect("the row states its stdout");
    text.replace("\\n", "\n")
}

/// Every machine runs the row to exit 0 and prints the header's text.
fn runs(row: &str, lines: usize) {
    let path = corpus(row);
    let source = std::fs::read_to_string(&path).expect("the row reads");
    let want = header_stdout(&source);
    assert_eq!(want.lines().count(), lines, "{row}: lines in the header");
    for (machine, record) in records(&path, row) {
        assert_eq!(record["verdict"], "exit(0)", "{machine} {row}: {record}");
        assert_eq!(
            record["stdout_inline"].as_str(),
            Some(want.as_str()),
            "{machine} {row}: {record}"
        );
    }
}

/// Every compiled machine refuses the row by `code` at `at` and nowhere else.
/// lupin has no typecheck rung: it carries the code or it declines the call.
fn refused(row: &str, code: &str, at: (u64, u64)) {
    for (machine, record) in records(&corpus(row), row) {
        if machine == "lupin" && record["verdict"] == "unsupported" {
            continue;
        }
        assert_eq!(
            record["verdict"],
            format!("fail({code})"),
            "{machine} {row}: {record}"
        );
        let errors: Vec<_> = record["diagnostics"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|d| d["severity"] != "warning")
            .map(|d| (d["code"].clone(), d["span"].clone()))
            .collect();
        assert_eq!(
            errors,
            vec![(serde_json::json!(code), serde_json::json!([at.0, at.1]))],
            "{machine} {row}: {record}"
        );
    }
}

#[test]
fn the_edges_with_each_other() {
    runs("typecheck/mul_wide_values.lu", 36);
}

#[test]
fn constants_have_both_halves() {
    runs("comptime/mul_wide_const.lu", 36);
}

#[test]
fn literals_adopt_the_parameter_type() {
    runs("typecheck/mul_wide_literals.lu", 4);
}

#[test]
fn operands_once_and_either_half() {
    runs("typecheck/mul_wide_halves.lu", 8);
}

#[test]
fn a_product_allocates_nothing() {
    runs("memory/region_mul_wide_free.lu", 1);
}

#[test]
fn wrapping_constants_fold_with_the_wrap() {
    runs("comptime/wrapping_fold_edges.lu", 4);
}

/// The module's own function wins the name on every machine, and each
/// compiled machine warns W0304. (lupin reads its warning list from the spec
/// it pins, which has the name once its pin moves.)
#[test]
fn a_modules_own_name_wins_and_warns() {
    let row = "lints/shadow_mul_wide.lu";
    runs(row, 1);
    for (machine, record) in records(&corpus(row), row) {
        let codes: Vec<_> = record["diagnostics"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|d| d["code"].as_str().unwrap_or("?").to_string())
            .collect();
        if machine != "lupin" {
            assert_eq!(codes, ["W0304"], "{machine} {row}: {record}");
        }
    }
}

#[test]
fn a_plain_u64_is_e0401() {
    refused("typecheck/mul_wide_u64_value.lu", "E0401", (269, 270));
}

#[test]
fn a_signed_value_is_e0401() {
    refused("typecheck/mul_wide_signed_value.lu", "E0401", (262, 263));
}

#[test]
fn one_argument_is_e0402() {
    refused("typecheck/mul_wide_one_argument.lu", "E0402", (191, 206));
}

#[test]
fn three_arguments_are_e0402() {
    refused("typecheck/mul_wide_three_arguments.lu", "E0402", (194, 215));
}

fn scratch(name: &str, source: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
    std::fs::create_dir_all(&dir).expect("scratch");
    let path = dir.join("main.lu");
    std::fs::write(&path, source).expect("the program");
    path
}

/// Used as a value it is what every builtin function is: declined by name.
#[test]
fn as_a_value_it_is_declined() {
    let path = scratch(
        "mul_wide_as_value",
        "fn main() {\n    let f = u64_mul_wide\n    print(\"{f(2, 3).0}\")\n}\n",
    );
    for (machine, record) in records(&path, "as a value") {
        if machine != "lupin" {
            assert_eq!(record["verdict"], "unsupported", "{machine}: {record}");
        }
    }
}

// ---------------------------------------------------------------- the sweep --

const SEED: u64 = 0x9e37_79b9_7f4a_7c15;
const PRIME: u64 = 0x0000_0100_0000_01b3;

/// The last line, computed by Python's integers from the same seed.
const PYTHON_LAST: &str = "60fcfdeaff8f966c 7df6ffe2f1a01658";

const SWEEP: &str = r#"
fn main() {
    let prime: wrapping[u64] = 0x100000001b3
    var s: wrapping[u64] = 0x9e3779b97f4a7c15
    var lows: wrapping[u64] = 0
    var highs: wrapping[u64] = 0
    for i in 1..=100000 {
        s = s ^ (s << 13)
        s = s ^ (s >> 7)
        s = s ^ (s << 17)
        let a = s
        s = s ^ (s << 13)
        s = s ^ (s >> 7)
        s = s ^ (s << 17)
        let (low, high) = u64_mul_wide(a, s)
        lows = (lows ^ low) * prime
        highs = (highs ^ high) * prime
        if i % 1000 == 0 {
            print("{lows:x} {highs:x}")
        }
    }
}
"#;

fn step(s: &mut u64) -> u64 {
    *s ^= *s << 13;
    *s ^= *s >> 7;
    *s ^= *s << 17;
    *s
}

#[test]
fn seeded_pairs_have_both_halves() {
    let path = scratch("mul_wide_sweep", SWEEP);
    let (mut s, mut lows, mut highs) = (SEED, 0u64, 0u64);
    let mut want = String::new();
    for i in 1..=100_000 {
        let a = step(&mut s);
        let product = u128::from(a) * u128::from(step(&mut s));
        lows = (lows ^ product as u64).wrapping_mul(PRIME);
        highs = (highs ^ (product >> 64) as u64).wrapping_mul(PRIME);
        if i % 1000 == 0 {
            want.push_str(&format!("{lows:x} {highs:x}\n"));
        }
    }
    assert_eq!(want.lines().count(), 100);
    assert_eq!(want.lines().last(), Some(PYTHON_LAST));
    for (machine, record) in records(&path, "sweep") {
        assert_eq!(record["verdict"], "exit(0)", "{machine}: {record}");
        assert_eq!(
            record["stdout_inline"],
            want.as_str(),
            "{machine}: {record}"
        );
    }
}
