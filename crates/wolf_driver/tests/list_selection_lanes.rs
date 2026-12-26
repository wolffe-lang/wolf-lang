//! A List read, slice or store selects the current receiver after its operands (#1529).
mod lane_exit;

use std::path::{Path, PathBuf};
use std::process::Command;

fn run(case: &str, verdict: &str, stdout: &str) {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let file = root
        .join("tests/fixtures/list_selection")
        .join(case)
        .join("main.lu");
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
        // lupin 0.1.64 copies the receiver before evaluating a slice.
        let (verdict, stdout) = if machine == "lupin" && rec["impl_version"] == "0.1.64" {
            match case {
                "span" => ("exit(0)", "lo\nhi\n[1, 2, 3, 4]\n"),
                "upper" => ("exit(0)", "lo\nhi\n[1, 2] [9, 8]\n"),
                "open" => ("exit(0)", "grow\nshrink\n[2] [4, 5, 6]\n"),
                "nested_slice" => ("exit(0)", "outer\nlo\nhi\n[1, 2] 1\n"),
                _ => (verdict, stdout),
            }
        } else {
            (verdict, stdout)
        };
        if rec["verdict"] != verdict || rec["stdout_inline"].as_str().unwrap_or_default() != stdout
        {
            wrong.push(format!("{machine} wanted {verdict} {stdout:?}, got {rec}"));
        }
    }
    assert!(wrong.is_empty(), "{case}: {}", wrong.join("\n"));
}

macro_rules! row {
    ($case:ident, $verdict:literal, $stdout:literal) => {
        #[test]
        fn $case() {
            run(stringify!($case), $verdict, $stdout);
        }
    };
}

row!(original, "exit(0)", "8\n");
row!(swaps, "exit(0)", "A\nB\n8 2 4\n");
row!(field, "exit(0)", "field\nwhole\n8 4\n");
row!(nested, "exit(0)", "outer\ninner\n9 1\n");
row!(grow, "exit(0)", "grow\n7\n");
row!(shrink, "trap(bounds)", "shrink\n");
row!(span, "trap(bounds)", "lo\nhi\n");
row!(upper, "exit(0)", "lo\nhi\n[9, 8] [9, 8]\n");
row!(open, "exit(0)", "grow\nshrink\n[5, 6, 7] [8]\n");
row!(nested_slice, "exit(0)", "outer\nlo\nhi\n[8, 9] 1\n");
row!(
    temporary,
    "exit(0)",
    "base\nindex\nbase\nlo\nhi\n3 [1, 2]\n"
);
row!(propagate, "exit(0)", "stop\n6\n");

// A store obtains its address *after* the right-hand side. A reload of
// the old header's data pointer is not a reload of the binding itself.
row!(store_rhs, "exit(0)", "index\nrhs\n[5, 8]\n");
row!(store_index, "exit(0)", "index\nrhs\n[14, 8]\n");
