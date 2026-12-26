//! The bits of a float (wolf-std#103) on the checked machine, native and
//! release, and on lupin as the fourth machine: `f64_bits` and
//! `f64_from_bits` (`[type.float.bits]`), a move that keeps every bit
//! (`[type.float.move]`), a unary minus that flips the sign bit alone
//! (`[type.float.neg]`), a NaN from arithmetic that is promised to be a NaN
//! and no more (`[type.float.nan]`), and the text of a NaN and an infinity
//! (`[type.interp.nonfinite]`).
//!
//! 1. **The corpus rows**, each held to its own `check:` header. A driver
//!    test beside them because `cargo xtask corpus` runs the native machine
//!    alone.
//! 2. **The sweep**: 4096 seeded patterns, each taken to a float and back and
//!    negated, folded into one digest per 512 and compared with this file's
//!    own integer arithmetic, so four machines agreeing on a wrong answer is
//!    still red.
//!
//! lupin 0.1.64, the release the pairing names today, has neither function
//! and declines them; it is reported and not held. Any other lupin is held to
//! the same answers as the compiled tiers.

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

fn lupin_binary() -> Option<PathBuf> {
    let lupin = std::env::var_os("LUPIN").map(PathBuf::from).or_else(|| {
        let mut dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        while dir.pop() {
            let candidate = dir.join("../wolf-interp/target/release/lupin");
            if candidate.is_file() {
                return Some(candidate);
            }
        }
        None
    });
    if lupin.is_none() {
        assert!(
            std::env::var_os("WOLF_PAIRING_REQUIRE_SIBLING").is_none(),
            "required lupin missing"
        );
    }
    lupin
}

/// Published 0.1.64, at its release commit, has neither function. No other
/// build is let off, a later one that still reports 0.1.64 included.
fn without_the_pair(record: &serde_json::Value) -> bool {
    record["impl_version"] == "0.1.64"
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
    let Some(lupin) = lupin_binary() else {
        eprintln!("SKIP: lupin {what}: set LUPIN to run the fourth machine");
        return found;
    };
    let out = Command::new(lupin)
        .args(["conform-run", "--json"])
        .arg(path)
        .output()
        .expect("run lupin");
    let record = record_of(&out, &format!("lupin {what}"));
    if without_the_pair(&record) {
        eprintln!("SKIP: lupin {what}: 0.1.64 has no float bits pair");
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
            record["stdout_inline"].as_str().map(str::trim_end),
            Some(want.as_str()),
            "{machine} {row}: {record}"
        );
    }
}

/// Every compiled machine refuses the row by `code` at `at` and nowhere else.
/// lupin has no typecheck rung: it carries the code or it declines the call,
/// except for an `f32`, which it holds as an `f64` and so runs.
fn refused(row: &str, code: &str, at: (u64, u64), lupin_else: &str) {
    for (machine, record) in records(&corpus(row), row) {
        if machine == "lupin" && record["verdict"] == lupin_else {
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
fn values_have_their_encodings() {
    runs("typecheck/float_bits_values.lu", 8);
}

#[test]
fn encodings_build_their_values() {
    runs("typecheck/float_from_bits_values.lu", 13);
}

#[test]
fn patterns_round_trip() {
    runs("typecheck/float_bits_round_trip.lu", 22);
}

#[test]
fn moves_keep_the_bits() {
    runs("typecheck/float_bits_moves.lu", 17);
}

#[test]
fn a_pool_keeps_the_bits() {
    runs("typecheck/float_bits_pool.lu", 1);
}

#[test]
fn moves_between_tasks_keep_the_bits() {
    runs("conc/float_bits_tasks.lu", 4);
}

#[test]
fn minus_flips_the_sign_bit_alone() {
    runs("typecheck/float_bits_minus.lu", 23);
}

#[test]
fn nonfinite_values_have_their_text() {
    runs("strings/float_nonfinite_text.lu", 32);
}

#[test]
fn constants_keep_the_bits() {
    runs("comptime/float_bits_const.lu", 7);
}

#[test]
fn literals_adopt_the_parameter_type() {
    runs("typecheck/float_bits_literals.lu", 8);
}

#[test]
fn arithmetic_answers_a_nan() {
    runs("typecheck/float_nan_arithmetic.lu", 1);
}

/// The module's own function wins the name on every machine, and each
/// compiled machine warns W0304. (lupin reads its warning list from the spec
/// it pins, which has the name once its pin moves.)
#[test]
fn a_modules_own_name_wins_and_warns() {
    let row = "lints/shadow_float_bits.lu";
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
fn an_int_value_is_e0401() {
    refused(
        "typecheck/float_bits_int_value.lu",
        "E0401",
        (281, 282),
        "unsupported",
    );
}

#[test]
fn an_f32_value_is_e0401() {
    refused(
        "typecheck/float_bits_f32.lu",
        "E0401",
        (214, 215),
        "exit(0)",
    );
}

#[test]
fn a_wrapping_value_is_e0401() {
    refused(
        "typecheck/float_from_bits_wrapping.lu",
        "E0401",
        (285, 286),
        "unsupported",
    );
}

#[test]
fn no_argument_is_e0402() {
    refused(
        "typecheck/float_bits_no_argument.lu",
        "E0402",
        (189, 199),
        "unsupported",
    );
}

#[test]
fn two_arguments_are_e0402() {
    refused(
        "typecheck/float_from_bits_two_arguments.lu",
        "E0402",
        (194, 213),
        "unsupported",
    );
}

// ---------------------------------------------------------------- the sweep --

const SEED: u64 = 0x9e37_79b9_7f4a_7c15;
const PRIME: u64 = 0x0000_0100_0000_01b3;

const SWEEP: &str = r#"fn main() {
    let prime: wrapping[u64] = 0x00000100000001b3
    var s: wrapping[u64] = 0x9e3779b97f4a7c15
    var trip: wrapping[u64] = 0
    var minus: wrapping[u64] = 0
    var i = 0
    while i < 4096 {
        s = s ^ (s << 13)
        s = s ^ (s >> 7)
        s = s ^ (s << 17)
        // Every fourth pattern is a NaN or an infinity.
        var p = s as u64
        if i % 4 == 0 {
            p = p | 0x7ff0000000000000
        }
        let v = f64_from_bits(p)
        trip = (trip ^ (f64_bits(v) as wrapping[u64])) * prime
        minus = (minus ^ (f64_bits(-v) as wrapping[u64])) * prime
        i += 1
        if i % 512 == 0 {
            print("{i} {trip as u64} {minus as u64}")
        }
    }
}
"#;

#[test]
fn seeded_patterns_round_trip_and_negate() {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("float_bits_sweep");
    std::fs::create_dir_all(&dir).expect("scratch");
    let path = dir.join("main.lu");
    std::fs::write(&path, SWEEP).expect("the program");
    let (mut s, mut trip, mut minus) = (SEED, 0u64, 0u64);
    let mut want = String::new();
    for i in 0u64..4096 {
        s ^= s << 13;
        s ^= s >> 7;
        s ^= s << 17;
        let p = if i % 4 == 0 {
            s | 0x7ff0_0000_0000_0000
        } else {
            s
        };
        trip = (trip ^ p).wrapping_mul(PRIME);
        minus = (minus ^ p ^ (1 << 63)).wrapping_mul(PRIME);
        if (i + 1) % 512 == 0 {
            want.push_str(&format!("{} {trip} {minus}\n", i + 1));
        }
    }
    assert_eq!(want.lines().count(), 8);
    for (machine, record) in records(&path, "sweep") {
        assert_eq!(record["verdict"], "exit(0)", "{machine}: {record}");
        assert_eq!(
            record["stdout_inline"],
            want.as_str(),
            "{machine}: {record}"
        );
    }
}
