//! `wolf build --release --one-unit` and `wolf run --release --one-unit`
//! build the program as one codegen unit: the whole-program phase
//! partitions with at most one cluster, so every function lands in one
//! unit and clang sees the whole program. The default build is unchanged,
//! and the debug tier refuses the flag by name.
//!
//! Off the release tier's matrix (linux/x86-64 and macOS/aarch64) the
//! backend refuses the host by name after the codegen report is printed:
//! the partition rows still read that report, and the rows that need a
//! built program say so and stop.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};

const OFF_MATRIX: bool = !(cfg!(all(target_os = "linux", target_arch = "x86_64"))
    || cfg!(all(target_os = "macos", target_arch = "aarch64")));

/// The debug tier's refusal, word for word.
const REFUSAL: &str = "--one-unit sets the release tier's codegen units; pass --release";

fn repo(rel: &str) -> PathBuf {
    let p = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join(rel);
    assert!(p.is_file(), "missing: {}", p.display());
    p
}

fn fixture() -> PathBuf {
    repo("crates/wolf_driver/tests/fixtures/cluster_stability/base.lu")
}

/// `cargo test -p wolf_driver` does not build the runtime's staticlib,
/// and every native link needs it.
fn ensure_rt_staticlib() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let status = Command::new(env!("CARGO"))
            .args(["build", "-p", "wolf_rt"])
            .status()
            .expect("cargo builds wolf_rt");
        assert!(status.success(), "wolf_rt staticlib build failed");
    });
}

static CALLS: AtomicUsize = AtomicUsize::new(0);

/// A fresh directory holding `src` as `p.lu`.
fn scratch(tag: &str, src: &Path) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("one_unit")
        .join(format!(
            "{tag}-{}-{}",
            std::process::id(),
            CALLS.fetch_add(1, Ordering::Relaxed)
        ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch directory");
    std::fs::copy(src, dir.join("p.lu")).expect("copy the program");
    dir
}

fn wolf(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_wolf"))
        .current_dir(dir)
        .args(args)
        .output()
        .expect("wolf runs")
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

/// Whether a failed release build failed only because this host is off
/// the release tier's matrix (the backend's refusal, by name).
fn refused_off_matrix(out: &Output) -> bool {
    !out.status.success()
        && OFF_MATRIX
        && stderr(out).contains("this host cannot run the release tier")
}

/// The report's `cluster` lines, as their member lists.
fn clusters(report: &str) -> Vec<BTreeSet<String>> {
    report
        .lines()
        .filter_map(|l| l.strip_prefix("cluster "))
        .map(|rest| {
            rest.split("members=[")
                .nth(1)
                .and_then(|m| m.split(']').next())
                .unwrap_or("")
                .split(',')
                .filter(|m| !m.is_empty())
                .map(String::from)
                .collect()
        })
        .collect()
}

/// The functions the report's summary index lists.
fn functions(report: &str) -> BTreeSet<String> {
    report
        .lines()
        .filter_map(|l| l.strip_prefix("fn "))
        .filter_map(|rest| rest.split_whitespace().next())
        .map(String::from)
        .collect()
}

/// `wolf build: codegen N unit(s)`'s N, when the build printed it.
fn codegen_units(err: &str) -> Option<usize> {
    err.lines()
        .find_map(|l| l.strip_prefix("wolf build: codegen "))
        .and_then(|rest| rest.split_whitespace().next())
        .and_then(|n| n.parse().ok())
}

/// The fixture splits into several units by default and into exactly one
/// under the flag, which holds every function the report lists.
#[test]
fn the_flag_builds_one_unit() {
    ensure_rt_staticlib();
    let dir = scratch("flag", &fixture());
    let default = wolf(
        &dir,
        &[
            "build",
            "--release",
            "--codegen-report",
            "--verbose",
            "p.lu",
            "-o",
            "d",
        ],
    );
    let one = wolf(
        &dir,
        &[
            "build",
            "--release",
            "--one-unit",
            "--codegen-report",
            "--verbose",
            "p.lu",
            "-o",
            "o",
        ],
    );
    for (label, out) in [("default", &default), ("one-unit", &one)] {
        assert!(
            out.status.success() || refused_off_matrix(out),
            "{label}: {}",
            stderr(out)
        );
    }
    let (d, o) = (stderr(&default), stderr(&one));
    let split = clusters(&d);
    assert!(
        split.len() >= 2,
        "the fixture must split by default for this row to mean anything: {split:?}"
    );
    let units = clusters(&o);
    assert_eq!(units.len(), 1, "one-unit report:\n{o}");
    let listed = functions(&o);
    assert!(
        !listed.is_empty() && listed.is_subset(&units[0]),
        "the one unit holds every function the report lists: {listed:?} vs {:?}",
        units[0]
    );
    assert!(
        o.lines()
            .any(|l| l.contains("whole-program:") && l.contains("-> 1 cluster(s)")),
        "one-unit report:\n{o}"
    );
    if !OFF_MATRIX {
        assert_eq!(codegen_units(&o), Some(1), "one-unit build:\n{o}");
        assert!(
            codegen_units(&d).is_some_and(|n| n >= 2),
            "the default build has several units:\n{d}"
        );
    }
}

/// Built either way, each program prints the same and exits the same; one
/// of them is also run through `wolf run --release --one-unit`.
#[test]
fn one_unit_runs_as_the_default_build_does() {
    if OFF_MATRIX {
        eprintln!("SKIP: the release tier does not target this host; no program can be built");
        return;
    }
    ensure_rt_staticlib();
    let programs = [
        repo("corpus/hello.lu"),
        repo("corpus/projects/wordtree.lu"),
        fixture(),
        repo("corpus/conc/chan_drain_after_inclusive_loop.lu"),
    ];
    for src in &programs {
        let dir = scratch("runs", src);
        let mut seen = Vec::new();
        for (exe, flags) in [("d", &[][..]), ("o", &["--one-unit"][..])] {
            let mut args = vec!["build", "--release"];
            args.extend_from_slice(flags);
            args.extend_from_slice(&["p.lu", "-o", exe]);
            let built = wolf(&dir, &args);
            assert!(
                built.status.success(),
                "{} {flags:?}: {}",
                src.display(),
                stderr(&built)
            );
            let ran = Command::new(dir.join(exe))
                .output()
                .expect("the program runs");
            seen.push((ran.status.code(), ran.stdout));
        }
        assert_eq!(
            seen[0],
            seen[1],
            "{}: the default and one-unit builds differ",
            src.display()
        );
    }
    let src = repo("corpus/conc/chan_drain_after_inclusive_loop.lu");
    let dir = scratch("run-cmd", &src);
    let built = wolf(&dir, &["build", "--release", "p.lu", "-o", "d"]);
    assert!(built.status.success(), "{}", stderr(&built));
    let want = Command::new(dir.join("d"))
        .output()
        .expect("the program runs");
    let ran = wolf(&dir, &["run", "--release", "--one-unit", "p.lu"]);
    assert_eq!(
        (ran.status.code(), &ran.stdout),
        (want.status.code(), &want.stdout),
        "wolf run --release --one-unit: {}",
        stderr(&ran)
    );
}

/// Without `--release`, `wolf build` and `wolf run` refuse the flag by name
/// before any work.
#[test]
fn the_debug_tier_refuses_the_flag_by_name() {
    for cmd in ["build", "run"] {
        let dir = scratch("refuse", &repo("corpus/hello.lu"));
        let mut args = vec![cmd, "--one-unit", "p.lu"];
        if cmd == "build" {
            args.extend_from_slice(&["-o", "p"]);
        }
        let out = wolf(&dir, &args);
        let err = stderr(&out);
        assert_eq!(out.status.code(), Some(2), "wolf {cmd} --one-unit: {err}");
        assert!(err.contains(REFUSAL), "wolf {cmd} --one-unit: {err}");
        assert!(
            out.stdout.is_empty(),
            "wolf {cmd} ran something: {}",
            String::from_utf8_lossy(&out.stdout)
        );
        assert!(!dir.join("p").exists(), "wolf {cmd} built a program");
        assert!(
            !dir.join(".lu-cache").exists(),
            "wolf {cmd} started a build"
        );
    }
}

/// One program in one cache: the default build compiles its units; the
/// flag then compiles its one unit; the flag again reuses it.
#[test]
fn switching_rebuilds_once() {
    if OFF_MATRIX {
        eprintln!("SKIP: the release tier does not target this host; no object is cached");
        return;
    }
    ensure_rt_staticlib();
    let dir = scratch("cache", &fixture());
    let unit_lines = |out: &Output| -> Vec<String> {
        stderr(out)
            .lines()
            .filter(|l| {
                l.starts_with("wolf build: c")
                    && (l.contains(": compiled (") || l.contains(": reused object"))
            })
            .map(String::from)
            .collect()
    };
    let first = wolf(
        &dir,
        &["build", "--release", "--verbose", "p.lu", "-o", "p"],
    );
    assert!(first.status.success(), "{}", stderr(&first));
    let default_units = unit_lines(&first);
    assert!(
        default_units.len() >= 2 && default_units.iter().all(|l| l.contains(": compiled (")),
        "the default build compiles its units: {default_units:?}"
    );
    let flagged = [
        "build",
        "--release",
        "--one-unit",
        "--verbose",
        "p.lu",
        "-o",
        "p",
    ];
    let second = wolf(&dir, &flagged);
    assert!(second.status.success(), "{}", stderr(&second));
    let units = unit_lines(&second);
    assert_eq!(units.len(), 1, "one unit: {units:?}");
    assert!(
        units[0].contains(": compiled ("),
        "switching compiles: {units:?}"
    );
    let third = wolf(&dir, &flagged);
    assert!(third.status.success(), "{}", stderr(&third));
    let units = unit_lines(&third);
    assert_eq!(units.len(), 1, "one unit: {units:?}");
    assert!(
        units[0].contains(": reused object"),
        "the same setting reuses: {units:?}"
    );
}

/// A script's whole-executable cache must not hand back a default build
/// when the flag is asked for: `wolf run --release` warms the script,
/// `--one-unit` then builds one unit, and only the same setting is warm.
#[test]
fn a_warm_script_does_not_ignore_the_flag() {
    if OFF_MATRIX {
        eprintln!("SKIP: the release tier does not target this host; no script can be built");
        return;
    }
    ensure_rt_staticlib();
    let root = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("one_unit")
        .join(format!(
            "script-{}-{}",
            std::process::id(),
            CALLS.fetch_add(1, Ordering::Relaxed)
        ));
    let _ = std::fs::remove_dir_all(&root);
    let home = root.join("home");
    std::fs::create_dir_all(&home).expect("scratch home");
    let source = root.join("s.lu");
    std::fs::write(
        &source,
        "#!/usr/bin/env wolf\nfn helper(x: int) -> int { x + 1 }\nfn main() -> int { helper(-1) }\n",
    )
    .expect("write the script");
    let call = |flags: &[&str]| -> String {
        let out = Command::new(env!("CARGO_BIN_EXE_wolf"))
            .args(["run", "--release", "--verbose"])
            .args(flags)
            .arg(&source)
            .env("WOLF_CACHE", root.join("cache"))
            .env("HOME", &home)
            .env("SHELL", "/bin/sh")
            .output()
            .expect("wolf runs");
        let err = stderr(&out);
        assert!(out.status.success(), "wolf run {flags:?}: {err}");
        err
    };
    let warm = |err: &str| err.contains("warm —");
    assert!(!warm(&call(&[])), "the first run builds");
    assert!(warm(&call(&[])), "the same setting is warm");
    let one = call(&["--one-unit"]);
    assert!(
        !warm(&one),
        "the flag must not reuse the default build:\n{one}"
    );
    assert_eq!(codegen_units(&one), Some(1), "one unit:\n{one}");
    assert!(
        warm(&call(&["--one-unit"])),
        "the same setting is warm again"
    );
}
