//! Cascade posture: a wrecked file gets a bounded report, not a
//! scrolling wall. One root cause should be reachable from the top of
//! the terminal, so the report caps and then says how many it held back
//! and how to see them (`--error-limit`).
//!
//! Exit statuses here follow `[conf.exit]` (s169): a static
//! rejection is **2**, not 1 — 1 is what a program that RAN and
//! returned an error out of `main` exits with, and the two were
//! indistinguishable at the process level until the clause ruled.

mod lane_exit;

use std::path::{Path, PathBuf};
use std::process::Command;

fn wolf() -> &'static str {
    lane_exit::wolf()
}

fn fixture(case: &str, src: &[u8]) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(case);
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("mkdir fixture");
    std::fs::write(dir.join("main.lu"), src).expect("write main");
    dir
}

/// Deliberate garbage that makes the parser report a great deal: many
/// independent statement-level wrecks, one per line, so the count comes
/// from breadth rather than from one cascade.
fn wreckage(lines: usize) -> Vec<u8> {
    let mut src = String::from("fn main() -> !int {\n");
    for i in 0..lines {
        src.push_str(&format!("    let = {i} +\n"));
    }
    src.push_str("    0\n}\n");
    src.into_bytes()
}

/// (exit code, stderr) from `wolf build --emit=wir` with extra flags.
fn build(dir: &Path, extra: &[&str]) -> (i32, String) {
    let out = Command::new(wolf())
        .arg("build")
        .arg(dir.join("main.lu"))
        .arg("-o")
        .arg(dir.join("out.wir"))
        .arg("--emit=wir")
        .arg("--no-cache")
        .args(extra)
        .output()
        .expect("run wolf build");
    (
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

fn report_headers(stderr: &str) -> impl Iterator<Item = &str> {
    stderr
        .lines()
        .filter(|l| l.starts_with("error[") || l.starts_with("warning["))
}

fn count_reports(stderr: &str) -> usize {
    report_headers(stderr).count()
}

#[test]
fn a_wrecked_file_reports_at_most_the_cap_and_says_how_many_it_held_back() {
    let dir = fixture("error-cap-default", &wreckage(200));
    let (code, err) = build(&dir, &[]);
    assert_eq!(code, 2, "the file must not compile:\n{err}");
    let shown = count_reports(&err);
    assert!(
        shown > 0 && shown <= 25,
        "expected a capped report, got {shown} diagnostics"
    );
    assert!(
        err.contains("not shown"),
        "a capped report must account for what it held back:\n{err}"
    );
    assert!(
        err.contains("--error-limit=0"),
        "the cap must name its own escape hatch:\n{err}"
    );
}

#[test]
fn error_limit_zero_prints_everything() {
    let dir = fixture("error-cap-unlimited", &wreckage(200));
    let (_, capped) = build(&dir, &[]);
    let (code, all) = build(&dir, &["--error-limit=0"]);
    assert_eq!(code, 2);
    assert!(
        count_reports(&all) > count_reports(&capped),
        "--error-limit=0 must lift the cap ({} vs {})",
        count_reports(&all),
        count_reports(&capped)
    );
    assert!(
        !all.contains("not shown"),
        "an uncapped report has nothing to account for:\n{all}"
    );
}

#[test]
fn a_small_error_list_arrives_whole_with_no_summary_line() {
    let dir = fixture("error-cap-small", &wreckage(2));
    let (code, err) = build(&dir, &[]);
    assert_eq!(code, 2);
    assert!(
        !err.contains("not shown"),
        "a report under the cap must not mention a cap:\n{err}"
    );
}

#[test]
fn a_bad_error_limit_is_a_usage_error() {
    let dir = fixture("error-cap-badflag", &wreckage(2));
    let (code, err) = build(&dir, &["--error-limit=lots"]);
    assert_eq!(code, 2, "a malformed flag is a usage error:\n{err}");
    assert!(err.contains("--error-limit"), "the message names the flag");
}

/// Build stops before code generation in these rows; run and test stop
/// before they can execute the rejected file.
fn reject(dir: &Path, verb: &str, extra: &[&str]) -> String {
    let out = Command::new(wolf())
        .arg(verb)
        .args(extra)
        .arg(dir.join("main.lu"))
        .output()
        .unwrap_or_else(|e| panic!("run wolf {verb}: {e}"));
    let err = String::from_utf8_lossy(&out.stderr).into_owned();
    assert_eq!(
        out.status.code(),
        Some(if verb == "test" { 1 } else { 2 }),
        "{verb}: {err}"
    );
    err
}

fn above_the_cap(verb: &str) {
    let mut src = String::new();
    for i in 0..40 {
        src.push_str(&format!("pub fn api_{i}() -> int {{ return {i} }}\n"));
    }
    src.push_str("fn main() { missing_name() }\n");
    let dir = fixture(&format!("warnings-above-error-{verb}"), src.as_bytes());

    let all = reject(&dir, verb, &["--error-limit=0"]);
    assert!(
        report_headers(&all)
            .next()
            .unwrap_or_default()
            .starts_with("warning[W0313]"),
        "{all}"
    );
    assert_eq!(all.matches("warning[W0313]").count(), 40, "{all}");
    assert_eq!(all.matches("error[E0301]").count(), 1, "{all}");
    assert!(!all.contains("not shown"), "{all}");

    let err = reject(&dir, verb, &[]);
    assert!(
        report_headers(&err).next()
            == Some("error[E0301]: nothing named `missing_name` is in scope"),
        "{verb}: the first error must survive the earlier warnings:\n{err}"
    );
    assert_eq!(count_reports(&err), 25, "{err}");
    assert!(
        err.find("pub fn api_0(").unwrap() < err.find("pub fn api_23(").unwrap(),
        "{err}"
    );
    assert!(!err.contains("pub fn api_24("), "{err}");
    assert!(
        err.contains("0 more errors and 16 more warnings are not shown."),
        "{err}"
    );
    if verb != "test" {
        assert!(err.contains("`wolf --explain E0301`"), "{err}");
    }
}

#[test]
fn build_keeps_an_error_even_when_warnings_fill_the_cap() {
    above_the_cap("build");
}

#[test]
fn run_keeps_an_error_even_when_warnings_fill_the_cap() {
    above_the_cap("run");
}

#[test]
fn test_keeps_an_error_even_when_warnings_fill_the_cap() {
    above_the_cap("test");
}

fn interleaved(case: &str) -> PathBuf {
    fixture(
        case,
        b"pub fn api_a() -> int { return 0 }\n\
          fn a() { missing_a() }\n\
          pub fn api_b() -> int { return 0 }\n\
          fn b() { missing_b() }\n\
          fn main() { missing_c() }\n",
    )
}

#[test]
fn errors_take_the_entire_cap_when_more_errors_remain() {
    let dir = interleaved("interleaved-warning-error-cap");
    let err = reject(&dir, "build", &["--error-limit=2"]);
    let errors: Vec<_> = err
        .lines()
        .filter(|line| line.starts_with("error["))
        .collect();
    assert_eq!(
        errors,
        [
            "error[E0301]: nothing named `missing_a` is in scope",
            "error[E0301]: nothing named `missing_b` is in scope",
        ],
        "{err}"
    );
    assert_eq!(count_reports(&err), 2, "{err}");
    assert!(
        err.contains("1 more error and 2 more warnings are not shown."),
        "{err}"
    );
}

#[test]
fn closing_count_names_omitted_errors_and_warnings_separately() {
    let dir = interleaved("error-cap-closing-count");
    let err = reject(&dir, "build", &["--error-limit=1"]);
    assert_eq!(count_reports(&err), 1, "{err}");
    assert!(
        err.contains("2 more errors and 2 more warnings are not shown."),
        "the closing count must name both severities:\n{err}"
    );
}
