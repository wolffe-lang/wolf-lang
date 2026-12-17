//! Membership around the sign bit of a 64-bit range pattern (#1066).
mod lane_exit;

use std::path::Path;
use std::process::Command;

fn observe(case: &str, flag: &str, expected: Result<&str, &str>) {
    let entry = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/wide_range")
        .join(case)
        .join("main.lu");
    let out = Command::new(lane_exit::wolf())
        .args(["conform-run", "--json", flag])
        .arg(entry)
        .output()
        .unwrap();
    if flag != "--checked" && lane_exit::skipped(&out, flag, case) {
        return;
    }
    assert!(out.status.success(), "{out:?}");
    let r: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    match expected {
        Ok(text) => {
            assert_eq!(r["verdict"], "exit(0)", "{r}");
            assert_eq!(r["stdout_inline"], text, "{r}");
        }
        Err(code) => {
            assert_eq!(r["phase_reached"], "typecheck", "{r}");
            assert_eq!(r["verdict"], format!("fail({code})"), "{r}");
            assert!(r["stdout_inline"].is_null(), "{r}");
        }
    }
}

macro_rules! bounds {
    ($case:literal, $output:literal, $checked:ident, $native:ident, $release:ident) => {
        #[test]
        fn $checked() {
            observe($case, "--checked", Ok($output));
        }
        #[test]
        fn $native() {
            observe($case, "--native", Ok($output));
        }
        #[test]
        fn $release() {
            observe($case, "--release", Ok($output));
        }
    };
}

// Inputs: 2^63 - 1, 2^63 and 2^64 - 1. Zero means a hit.
bounds!(
    "decimal",
    "2\n0\n0\n",
    decimal_checked,
    decimal_native,
    decimal_release
);
bounds!("hex", "2\n0\n0\n", hex_checked, hex_native, hex_release);
bounds!("word", "2\n0\n0\n", word_checked, word_native, word_release);
bounds!(
    "wrapped",
    "2\n0\n0\n",
    wrapped_checked,
    wrapped_native,
    wrapped_release
);
bounds!(
    "nested",
    "0\n0\n2\n",
    nested_checked,
    nested_native,
    nested_release
);
bounds!(
    "exclusive",
    "0\n2\n2\n",
    exclusive_checked,
    exclusive_native,
    exclusive_release
);
// 1..=u64::MAX also tests 0 and 1 before those three points.
bounds!(
    "crossing",
    "2\n0\n0\n0\n0\n",
    crossing_checked,
    crossing_native,
    crossing_release
);

fn control(case: &str, expected: Result<&str, &str>) {
    for flag in ["--checked", "--native", "--release"] {
        observe(case, flag, expected);
    }
}

#[test]
fn signed_negative_misses() {
    control("signed", Ok("2\n0\n0\n"));
}

#[test]
fn narrow_unsigned() {
    control("narrow", Ok("2\n0\n0\n"));
}

#[test]
fn character_scalars() {
    control("char", Ok("0\n0\n2\n"));
}

#[test]
fn beyond_u64_does_not_wrap() {
    control("overflow", Err("E0415"));
}

#[test]
fn empty_range_is_still_empty() {
    control("empty", Err("E0815"));
}
