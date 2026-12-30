//! Site and storage witnesses for the environment and file text builtins.
//! An escape test only checks compilation: do not execute an escaped string.

mod lane_exit;

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

fn stage(name: &str, lane: &str) -> (PathBuf, PathBuf) {
    let driver = Path::new(env!("CARGO_MANIFEST_DIR"));
    let corpus = driver.join("../../corpus/memory");
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("host_string_region_lanes")
        .join(name)
        .join(lane);
    std::fs::create_dir_all(dir.join("home")).expect("scratch home");
    let entry = dir.join("main.lu");
    std::fs::copy(corpus.join(format!("{name}.lu")), &entry).expect("stage corpus row");
    (dir, entry)
}

fn isolated(program: &Path, dir: &Path) -> Command {
    let mut cmd = Command::new(program);
    cmd.current_dir(dir)
        .env("HOME", dir.join("home"))
        .env("SHELL", "/bin/sh")
        .env_remove("PROBE_PAYLOAD")
        .stdin(Stdio::null());
    cmd
}

fn record(entry: &Path, dir: &Path, execute: bool) -> serde_json::Value {
    let mut cmd = isolated(Path::new(lane_exit::wolf()), dir);
    cmd.args(["conform-run", "--json"]).arg(entry);
    if execute {
        cmd.arg("--checked");
    } else {
        cmd.arg("--phase=mem");
    }
    let out = cmd.output().expect("conform-run starts");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "conform-run failed: {out:?}");
    stdout
        .lines()
        .rev()
        .find_map(|line| serde_json::from_str(line).ok())
        .unwrap_or_else(|| panic!("missing conformance record: {stdout}"))
}

fn build(entry: &Path, dir: &Path, dest: &Path, release: bool, wir_only: bool) -> Output {
    let mut cmd = isolated(Path::new(lane_exit::wolf()), dir);
    cmd.args(["build", "--no-cache", "--error-limit=0"])
        .arg(entry)
        .arg("-o")
        .arg(dest);
    if release {
        cmd.arg("--release");
    }
    if wir_only {
        cmd.arg("--emit=wir");
    }
    cmd.output().expect("wolf build starts")
}

#[test]
fn host_strings_cannot_escape_their_region() {
    let mut failures = Vec::new();
    for (name, builtin) in [
        ("region_env_get_return", "env_get"),
        ("region_fs_read_text_return", "fs_read_text"),
    ] {
        let (dir, entry) = stage(name, "mem");
        let checked = record(&entry, &dir, false);
        if checked["verdict"].as_str() != Some("fail(E1010)") {
            failures.push(format!(
                "{name}: memory check did not refuse the escape: {checked}"
            ));
        }
        for (tier, release) in [("native", false), ("release", true)] {
            let (dir, entry) = stage(name, tier);
            let out = build(&entry, &dir, &dir.join("probe.wir"), release, true);
            let detail = String::from_utf8_lossy(&out.stderr);
            if out.status.success()
                || !detail.contains("error[E1010]")
                || !detail.contains(&format!("`{builtin}` builds this text"))
                || !detail.contains("`copy region { ... }`")
            {
                failures.push(format!(
                    "{name}: {tier} did not name the builtin and copy form in E1010: {detail}"
                ));
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn successful_host_text_is_charged_and_reclaimed() {
    let wanted = "charged true | reclaimed true | got true";
    let mut failures = Vec::new();
    for name in ["region_env_get_charged", "region_fs_read_text_charged"] {
        let (dir, entry) = stage(name, "checked");
        let checked = record(&entry, &dir, true);
        if checked["verdict"].as_str() != Some("exit(0)")
            || checked["stdout_inline"].as_str() != Some(wanted)
        {
            failures.push(format!("{name}: checked: {checked}"));
        }
        for (tier, release) in [("native", false), ("release", true)] {
            let (dir, entry) = stage(name, tier);
            let exe = dir.join(format!("probe{}", std::env::consts::EXE_SUFFIX));
            let out = build(&entry, &dir, &exe, release, false);
            if lane_exit::skipped(&out, tier, "wolf build") {
                eprintln!(
                    "SKIP: {name} {tier}: {}",
                    String::from_utf8_lossy(&out.stderr)
                );
                continue;
            }
            if !out.status.success() {
                failures.push(format!(
                    "{name}: {tier} build: {}",
                    String::from_utf8_lossy(&out.stderr)
                ));
                continue;
            }
            let run = isolated(&exe, &dir).output().expect("run storage probe");
            if !run.status.success() || run.stdout != wanted.as_bytes() {
                failures.push(format!("{name}: {tier}: {run:?}"));
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}
