//! A raw row binds to its aggregate slot. Only `?` stops the later calls (#1419).
mod lane_exit;

use std::path::{Path, PathBuf};
use std::process::Command;

fn run(case: &str, verdict: &str, stdout: &str) {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let file = if case == "literal" {
        root.join("../../corpus/rows/field_raw_call.lu")
    } else {
        root.join("tests/fixtures/raw_member")
            .join(case)
            .join("main.lu")
    };
    let lupin = std::env::var_os("LUPIN").map(PathBuf::from).or_else(|| {
        root.ancestors()
            .map(|p| p.join("../wolf-interp/target/release/lupin"))
            .find(|p| p.is_file())
    });
    let mut wrong = Vec::new();
    for machine in ["--checked", "--native", "--release", "lupin"] {
        let mut cmd = if machine == "lupin" {
            let Some(exe) = &lupin else {
                assert!(std::env::var_os("WOLF_PAIRING_REQUIRE_SIBLING").is_none());
                eprintln!("SKIP: no sibling lupin for {case} (set LUPIN)");
                continue;
            };
            let mut cmd = Command::new(exe);
            cmd.arg("conform-run");
            cmd
        } else {
            let mut cmd = Command::new(lane_exit::wolf());
            cmd.args(["conform-run", machine]);
            cmd
        };
        let out = cmd.arg("--json").arg(&file).output().unwrap();
        if machine != "lupin" && lane_exit::skipped(&out, machine, case) {
            continue;
        }
        assert!(out.status.success(), "{case} {machine}: {out:?}");
        let rec: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        eprintln!("READING {case} {machine} {rec}");

        // The two native tiers cannot yet store an error union in a
        // flat List. A different refusal is not evidence for this one.
        if case == "lists" && matches!(machine, "--native" | "--release") {
            assert_eq!(rec["verdict"], "unsupported", "{rec}");
            assert_eq!(rec["phase_reached"], "mem", "{rec}");
            assert_eq!(
                rec["x-unsupported-construct"], "List elements without a flat layout",
                "{rec}"
            );
            continue;
        }
        if rec["verdict"] != verdict || rec["stdout_inline"].as_str().unwrap_or_default() != stdout
        {
            wrong.push(format!("{machine} wanted {verdict} {stdout:?}, got {rec}"));
        }
    }
    assert!(wrong.is_empty(), "{case}: {}", wrong.join("\n"));
}

#[test]
fn literal() {
    run("literal", "exit(0)", "0\n");
}

#[test]
fn fields() {
    run("fields", "exit(0)", "M\nH\n1 6\nH\nM\n3 6\n");
}

#[test]
fn lists() {
    run("lists", "exit(0)", BOTH);
}

#[test]
fn tuples() {
    run("tuples", "exit(0)", BOTH);
}

#[test]
fn variants() {
    run("variants", "exit(0)", BOTH);
}

#[test]
fn propagation() {
    run("propagation", "exit(0)", "M\n9\n");
}

const BOTH: &str = "M\nH\n1 6\nH\nM\n6 4\n";
