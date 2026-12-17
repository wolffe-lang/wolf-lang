//! A type parameter can occur inside the subject of an impl (#1320).
mod lane_exit;

use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::Command;

fn fixture(dir: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/trait_coverage")
        .join(dir)
        .join("main.lu")
}

fn record(entry: &Path, flag: &str) -> Option<Value> {
    let out = Command::new(lane_exit::wolf())
        .args(["conform-run", "--json", flag])
        .arg(entry)
        .output()
        .unwrap();
    if matches!(flag, "--native" | "--release") && lane_exit::skipped(&out, flag, "generic impl") {
        return None;
    }
    assert!(out.status.success(), "{out:?}");
    Some(serde_json::from_slice(&out.stdout).unwrap())
}

fn header(subject: &str, second: Option<&str>, expected: &[&str]) {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(std::thread::current().name().unwrap());
    std::fs::create_dir_all(&dir).unwrap();
    let entry = dir.join("main.lu");
    let mut src = format!(
        "trait Show {{ fn show(self) -> int }}\n\
         struct Wrapped[K] {{ value: K }}\n\
         impl[K] Show for {subject} {{ fn show(self) -> int {{ 1 }} }}\n"
    );
    if let Some(other) = second {
        src.push_str(&format!(
            "impl Show for {other} {{ fn show(self) -> int {{ 2 }} }}\n"
        ));
    }
    src.push_str("fn main() { print(\"ok\") }\n");
    std::fs::write(&entry, src).unwrap();
    let r = record(&entry, "--phase=typecheck").unwrap();
    assert_eq!(r["phase_reached"], "typecheck", "{r}");
    let codes: Vec<_> = r["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .map(|d| d["code"].as_str().unwrap())
        .collect();
    assert_eq!(codes, expected, "{r}");
    let verdict = expected
        .first()
        .map_or_else(|| "pass".to_string(), |code| format!("fail({code})"));
    assert_eq!(r["verdict"], verdict, "{r}");
}

#[test]
fn covered_nominal() {
    header("Wrapped[K]", None, &[]);
}
#[test]
fn covered_list() {
    header("List[K]", None, &[]);
}
#[test]
fn covered_pool() {
    header("Pool[K]", None, &[]);
}
#[test]
fn covered_map_key() {
    header("Map[K, int]", None, &[]);
}
#[test]
fn covered_map_value() {
    header("Map[int, K]", None, &[]);
}
#[test]
fn covered_channel() {
    header("channel[K]", None, &[]);
}
#[test]
fn covered_proc() {
    header("Proc[K]", None, &[]);
}
#[test]
fn covered_nested() {
    header("Wrapped[List[Map[int, K]]]", None, &[]);
}
#[test]
fn covered_tuple() {
    header("(K, int)", None, &[]);
}
#[test]
fn covered_mutex() {
    header("Mutex[K]", None, &[]);
}
#[test]
fn uncovered_still_rejected() {
    header("Wrapped[int]", None, &["E0505"]);
}
#[test]
fn overlapping_nominal() {
    header("Wrapped[K]", Some("Wrapped[int]"), &["E0506"]);
}
#[test]
fn overlapping_proc() {
    header("Proc[K]", Some("Proc[int]"), &["E0506"]);
}

fn dispatch(flag: &str) {
    if let Some(r) = record(&fixture("wrapped"), flag) {
        assert_eq!(r["verdict"], "exit(0)", "{r}");
        assert_eq!(r["stdout_inline"], "1\n", "{r}");
    }
}

#[test]
fn wrapped_checked() {
    dispatch("--checked");
}
#[test]
fn wrapped_native() {
    dispatch("--native");
}
#[test]
fn wrapped_release() {
    dispatch("--release");
}

#[test]
fn disjoint_impls_do_not_share_a_body() {
    let entry = fixture("disjoint");
    let checked = record(&entry, "--phase=typecheck").unwrap();
    assert_eq!(checked["verdict"], "pass", "{checked}");
    for flag in ["--checked", "--native", "--release"] {
        if let Some(r) = record(&entry, flag) {
            assert_eq!(r["verdict"], "unsupported", "{r}");
            assert_eq!(
                r["x-unsupported-construct"], "multiple impls sharing a generic trait method name",
                "{r}"
            );
            assert!(r["stdout_inline"].is_null(), "{r}");
        }
    }
}
