//! A qualified variant is a value, not a field of a runtime module (#1101).
mod lane_exit;

use std::path::Path;
use std::process::Command;

fn observe(case: &str, flag: &str, verdict: &str, stdout: Option<&str>) {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/enum_value");
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("enum-{case}-{flag}"));
    std::fs::create_dir_all(&dir).unwrap();
    if !matches!(case, "local" | "field") {
        std::fs::create_dir_all(dir.join("m")).unwrap();
        let module = if case == "payload" {
            "module_payload.lu"
        } else {
            "module.lu"
        };
        std::fs::copy(root.join(module), dir.join("m/m.lu")).unwrap();
    }
    let entry = dir.join("main.lu");
    std::fs::copy(root.join(format!("{case}.lu")), &entry).unwrap();
    let out = Command::new(lane_exit::wolf())
        .args(["conform-run", "--json", flag])
        .arg(&entry)
        .output()
        .unwrap();
    if flag != "--checked" && lane_exit::skipped(&out, flag, case) {
        return;
    }
    assert!(out.status.success(), "{out:?}");
    let record: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(record["verdict"], verdict, "{case} {flag}: {record}");
    assert_eq!(
        record["stdout_inline"],
        serde_json::json!(stdout),
        "{record}"
    );
}

macro_rules! choices {
    ($case:literal, $checked:ident, $native:ident, $release:ident) => {
        #[test]
        fn $checked() {
            observe($case, "--checked", "exit(0)", Some("b\na\n"));
        }
        #[test]
        fn $native() {
            observe($case, "--native", "exit(0)", Some("b\na\n"));
        }
        #[test]
        fn $release() {
            observe($case, "--release", "exit(0)", Some("b\na\n"));
        }
    };
}

choices!("if", if_checked, if_native, if_release);
choices!("match", match_checked, match_native, match_release);
choices!("bound", bound_checked, bound_native, bound_release);
choices!("alias", alias_checked, alias_native, alias_release);

fn control(case: &str, verdict: &str, stdout: Option<&str>) {
    for flag in ["--checked", "--native", "--release"] {
        observe(case, flag, verdict, stdout);
    }
}

#[test]
fn local_enum() {
    control("local", "exit(0)", Some("b\na\n"));
}

#[test]
fn real_field_named_like_a_variant() {
    control("field", "exit(0)", Some("Did.B\n"));
}

#[test]
fn unknown_module() {
    control("typo", "fail(E0301)", None);
}

#[test]
fn payload_required() {
    control("payload", "fail(E0402)", None);
}
