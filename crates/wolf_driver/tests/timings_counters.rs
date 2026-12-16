//! Counted work rides `--timings=json` beside elapsed time: rows of scope
//! `counter` whose `count` is the work and whose `seconds` is zero. One
//! artifact and one parser serve both, and a count is the same on every
//! machine, so a gate can read it where it could not read seconds.
mod lane_exit;

use std::path::{Path, PathBuf};
use std::process::Command;

fn fixture(name: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("timings-counters-{name}"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("main.lu"), "fn main() -> !int { 0 }\n").unwrap();
    dir
}

/// The rows of one `wolf build` on `machine` with `--timings=json`, plus
/// `args`; `None` when the host refuses the machine and the run allows the
/// skip (`lane_exit::skipped` counts it).
fn rows(dir: &Path, machine: &str, args: &[&str]) -> Option<Vec<serde_json::Value>> {
    let path = dir.join("timings.json");
    let out = Command::new(lane_exit::wolf())
        .env_remove("WOLF_STD")
        .env_remove("WOLF_STATUS_AFTER")
        .env_remove("WOLF_MIDEND_STATS")
        .arg("build")
        .arg(dir.join("main.lu"))
        .args(args)
        .arg(format!("--timings=json:{}", path.display()))
        .arg("-o")
        .arg(dir.join("main.out"))
        .output()
        .unwrap();
    if lane_exit::skipped(&out, machine, &format!("wolf build {}", args.join(" "))) {
        return None;
    }
    assert!(
        out.status.success(),
        "{:?}\n{}",
        out.status,
        String::from_utf8_lossy(&out.stderr)
    );
    let data: serde_json::Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    Some(data["builds"][0]["rows"].as_array().unwrap().clone())
}

#[test]
fn a_release_build_reports_the_mid_ends_counters_as_rows() {
    let Some(rows) = rows(
        &fixture("release"),
        "release",
        &["--release", "--emit=llvm-ir"],
    ) else {
        return;
    };
    let counters: Vec<_> = rows.iter().filter(|r| r["scope"] == "counter").collect();
    for detail in ["funcs", "insts_before"] {
        assert!(
            counters
                .iter()
                .any(|r| r["phase"] == "midend" && r["detail"] == detail),
            "no midend counter `{detail}`: {rows:?}"
        );
    }
    for r in &counters {
        assert_eq!(
            r["seconds"].as_f64(),
            Some(0.0),
            "a count carries no time: {r}"
        );
        assert!(
            r["count"].as_u64().unwrap() > 0,
            "a reported count is not zero: {r}"
        );
    }
}

#[test]
fn a_build_without_the_mid_end_reports_no_counters() {
    let Some(rows) = rows(&fixture("native"), "native", &["--emit=wir"]) else {
        return;
    };
    assert!(
        rows.iter().all(|r| r["scope"] != "counter"),
        "the native tier runs no mid-end: {rows:?}"
    );
}
