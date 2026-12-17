//! An explicit WIR stop must not start the selected machine (#1456).
mod lane_exit;

use serde_json::Value;
use std::path::Path;
use std::process::Command;

const PROGRAM: &str = "fn main() { print(\"reached-main\") }\n";

fn command() -> Command {
    let name = std::thread::current().name().unwrap().to_owned();
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
    std::fs::create_dir_all(&dir).unwrap();
    let entry = dir.join("main.lu");
    std::fs::write(&entry, PROGRAM).unwrap();
    let mut cmd = Command::new(lane_exit::wolf());
    cmd.args(["conform-run", "--json"])
        .arg(entry)
        .env_remove("WOLF_CHECKED")
        .env_remove("WOLF_NATIVE")
        .env_remove("WOLF_RELEASE");
    cmd
}

fn stopped(cmd: &mut Command, phase: &str) {
    let out = cmd.arg(format!("--phase={phase}")).output().unwrap();
    assert!(out.status.success(), "{out:?}");
    let r: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(r["phase_reached"], phase, "{r}");
    assert_eq!(r["verdict"], "pass", "{r}");
    assert!(
        r["stdout_inline"].is_null() && r["stdout_sha256"].is_null(),
        "{r}"
    );
    assert_eq!(r["seeded"], false, "{r}");
}

fn wir(selector: &str) {
    let mut cmd = command();
    if selector.starts_with("--") {
        cmd.arg(selector);
    } else {
        cmd.env(selector, "1");
    }
    stopped(cmd.arg("--seed=7"), "wir");
}

#[test]
fn wir_checked_flag() {
    wir("--checked");
}

#[test]
fn wir_native_flag() {
    wir("--native");
}

#[test]
fn wir_release_flag() {
    wir("--release");
}

#[test]
fn wir_checked_env() {
    wir("WOLF_CHECKED");
}

#[test]
fn wir_native_env() {
    wir("WOLF_NATIVE");
}

#[test]
fn wir_release_env() {
    wir("WOLF_RELEASE");
}

#[test]
fn plain_wir_still_lowers() {
    stopped(&mut command(), "wir");
}

#[test]
fn mem_still_stops_earlier() {
    for flag in ["--checked", "--native", "--release"] {
        stopped(command().arg(flag), "mem");
    }
}

#[test]
fn selected_machines_still_run() {
    for flag in ["--checked", "--native", "--release"] {
        for phase in [None, Some("--phase=run")] {
            let out = command().arg(flag).args(phase).output().unwrap();
            if flag != "--checked" && lane_exit::skipped(&out, flag, "run marker") {
                continue;
            }
            assert!(out.status.success(), "{out:?}");
            let r: Value = serde_json::from_slice(&out.stdout).unwrap();
            assert_eq!(r["phase_reached"], "run", "{flag} {phase:?}: {r}");
            assert_eq!(r["verdict"], "exit(0)", "{r}");
            assert_eq!(r["stdout_inline"], "reached-main\n", "{r}");
        }
    }
}
