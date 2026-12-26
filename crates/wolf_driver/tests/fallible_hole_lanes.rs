//! wolf-lang#1100: a bare fallible hole still renders both alternatives,
//! but warns at the hole and traces a binding back to its call.
mod lane_exit;

use std::path::{Path, PathBuf};
use std::process::Command;

fn run(case: &str, text: &str, holes: &[&str], origins: &[&str]) {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let file = root
        .join("tests/fixtures/fallible_hole")
        .join(case)
        .join("main.lu");
    let src = std::fs::read_to_string(&file).unwrap();
    let mut offset = 0;
    let mut spans = Vec::new();
    for hole in holes {
        let start = offset + src[offset..].find(&format!("{{{hole}}}")).unwrap() + 1;
        offset = start + hole.len();
        spans.push(serde_json::json!([start, offset]));
    }
    let lupin = std::env::var_os("LUPIN").map(PathBuf::from).or_else(|| {
        root.ancestors()
            .map(|p| p.join("../wolf-interp/target/release/lupin"))
            .find(|p| p.is_file())
    });
    for machine in ["--checked", "--native", "--release", "lupin"] {
        if machine == "lupin" {
            let Some(exe) = &lupin else {
                assert!(std::env::var_os("WOLF_PAIRING_REQUIRE_SIBLING").is_none());
                eprintln!("SKIP: no sibling lupin for {case} (set LUPIN)");
                continue;
            };
            let out = Command::new(exe)
                .args(["conform-run", "--json"])
                .arg(&file)
                .output()
                .unwrap();
            assert!(out.status.success(), "{out:?}");
            let rec: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
            eprintln!("READING {case} lupin {rec}");
            assert_eq!(rec["verdict"], "exit(0)", "{rec}");
            assert_eq!(rec["stdout_inline"], text, "{rec}");
            continue;
        }
        for deny in [false, true] {
            let mut cmd = Command::new(lane_exit::wolf());
            cmd.args(["conform-run", "--json", machine]).arg(&file);
            if deny {
                cmd.arg("--deny-warnings");
            }
            let out = cmd.output().unwrap();
            if lane_exit::skipped(&out, machine, case) {
                continue;
            }
            assert!(out.status.success(), "{case} {machine}: {out:?}");
            let rec: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
            eprintln!("READING {case} {machine} deny={deny} {rec}");
            let stderr = String::from_utf8_lossy(&out.stderr);
            let errors = deny && !holes.is_empty();
            if errors {
                assert_eq!(rec["verdict"], "fail(W0605)", "{rec}");
                assert_eq!(rec["phase_reached"], "typecheck", "{rec}");
                assert!(rec["stdout_inline"].is_null(), "{rec}");
                assert_eq!(rec["warnings"], serde_json::json!([]));
            } else {
                assert_eq!(rec["verdict"], "exit(0)", "{rec}");
                assert_eq!(rec["stdout_inline"], text, "{rec}");
            }
            let diagnostics = rec["diagnostics"].as_array().unwrap();
            assert_eq!(diagnostics.len(), spans.len(), "{rec}");
            for (diag, span) in diagnostics.iter().zip(&spans) {
                assert_eq!(diag["code"], "W0605", "{rec}");
                assert_eq!(diag["span"], *span, "{rec}");
                assert_eq!(diag["severity"], if errors { "error" } else { "warning" });
            }
            if !holes.is_empty() {
                assert!(stderr.contains("int ! {missing}"), "{stderr}");
                assert!(
                    stderr.contains("`else`") && stderr.contains("`?`"),
                    "{stderr}"
                );
            }
            // Secondary labels must be in use order, not declaration order.
            let mut rest = stderr.as_ref();
            for call in origins {
                let (_, after) = rest.split_once(*call).unwrap_or_else(|| panic!("{stderr}"));
                rest = after
                    .split_once("this call produced the result")
                    .unwrap_or_else(|| panic!("{stderr}"))
                    .1;
            }
        }
    }
}

#[test]
fn direct() {
    run(
        "direct",
        "err\nok\nmissing 3\n",
        &["answer(false)", "answer(true)"],
        &[],
    );
}

#[test]
fn bound() {
    run(
        "bound",
        "ok\nerr\n3 missing\n",
        &["good", "bad"],
        &["answer(true)", "answer(false)"],
    );
}

#[test]
fn shadowed() {
    run(
        "shadowed",
        "err\nok\n3\nmissing\n",
        &["value", "value"],
        &["answer(true)", "answer(false)"],
    );
}

#[test]
fn handled() {
    run("handled", "err\nmissing\nok\n4 3\n", &[], &[]);
}

#[test]
fn empty() {
    run("empty", "8 8\n", &[], &[]);
}

#[test]
fn allowed() {
    run("allowed", "err\nmissing\n", &[], &[]);
}
