//! The four root texts leave the current region alone, but still cost shadow memory (#1504).
mod lane_exit;

use std::path::{Path, PathBuf};
use std::process::Command;

fn run(case: &str, verdict: &str, stdout: &str) {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let file = root
        .join("tests/fixtures/host_answer")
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
        // `[os.signal.group.note]` R8: the interpreter has no strsignal.
        if cfg!(unix) && case == "signal" && machine == "lupin" {
            assert_eq!(rec["verdict"], "unsupported", "{rec}");
            assert!(
                rec["x-unsupported"]
                    .as_str()
                    .is_some_and(|s| s.contains("os_signal_text") && s.contains("strsignal")),
                "{rec}"
            );
            continue;
        }
        // Unlike os_name and os_arch, this one still charges the current
        // region in lupin 0.1.64. Do not carry the exception to a new pin.
        let (verdict, stdout) =
            if case == "error" && machine == "lupin" && rec["impl_version"] == "0.1.64" {
                ("trap(alloc-contract)", "")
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

#[test]
fn name() {
    run("name", "exit(0)", "true true\n");
}

#[test]
fn arch() {
    run("arch", "exit(0)", "true true\n");
}

#[test]
fn signal() {
    // Windows answers the unsupported row; the handler supplies empty text.
    let want = if cfg!(windows) {
        "false true\n"
    } else {
        "true true\n"
    };
    run("signal", "exit(0)", want);
}

#[test]
fn error() {
    run("error", "exit(0)", "true true\n");
}

#[test]
fn forward() {
    run("forward", "exit(0)", "true true true true true\n");
}

#[test]
fn reverse() {
    run("reverse", "exit(0)", "true true true true true\n");
}

#[test]
fn ambient() {
    run("ambient", "trap(alloc-contract)", "got name\n");
}

#[test]
fn shadow() {
    use wolf_mem::ubcheck::{self, Budget, Verdict};
    use wolf_sema::{AliasTable, MemoryLoader, resolve_package_with, typecheck_package_with};

    run("shadow", "exit(0)", "true\n");
    // No interpolation or output in this pair: only the host answer can
    // exhaust the shadow budget. A literal costs nothing.
    for (expr, charged) in [("\"literal\"", false), ("os_name()", true)] {
        let mut files = MemoryLoader::new("budget");
        let source = format!("fn main() -> int {{\n    let s = {expr}\n    s.len - s.len\n}}\n");
        files.add_file(&[], "main.lu", &source);
        let res = resolve_package_with(&mut files, &AliasTable::default(), true).unwrap();
        let tc = typecheck_package_with(&res.package, true);
        assert!(!tc.has_errors(), "{:?}", tc.diagnostics);
        let budget = Budget {
            mem_bytes: 0,
            ..Budget::default()
        };
        match ubcheck::run_checked(&res.package, &tc, budget) {
            Err(reason) if charged => {
                assert_eq!(reason.construct, "shadow-memory budget exhausted")
            }
            Ok(out) if !charged => assert!(matches!(out.verdict, Verdict::Exit(0))),
            _ => panic!("wrong shadow budget result for {expr}"),
        }
    }
}
