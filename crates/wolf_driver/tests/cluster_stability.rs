//! An unrelated function added to a program must not move a hot cycle's
//! functions apart in the release tier's codegen units, nor change which
//! other callers and callees share a unit (wolf-lang#1238).
//!
//! clang inlines only within a unit, so a hot helper's shape follows the
//! units its callers land in. `base.lu` and `added.lu` differ only by one
//! called function, `extra`. Both are built with `--release --emit=llvm-ir
//! --codegen-report` (the partition is decided before clang runs), and the
//! report's cluster lines are read:
//! - the cycle `ra`..`re` and its `mut` helpers `peek` and `skip` share one
//!   unit in each build;
//! - every call edge between functions of `base.lu` keeps its same-unit
//!   status in `added.lu`.
//!
//! The partition is the mid-end's, chosen before any target is, and the
//! report is printed before the backend starts. Off the release tier's
//! matrix (linux/x86-64 and macOS/aarch64) the backend then refuses the
//! host by name, so there the rows read the same report from a refused
//! build: every claim is still checked, and only that refusal is accepted.

mod lane_exit;

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};

const HOT: &[&str] = &["ra", "rb", "rc", "rd", "re", "peek", "skip"];

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/cluster_stability")
        .join(name)
}

/// One scratch directory per call: the tests run in parallel and each
/// builds both fixtures.
static CALLS: AtomicUsize = AtomicUsize::new(0);

type Report = (BTreeMap<String, String>, BTreeSet<(String, String)>);

/// The hosts the release tier targets; anywhere else its backend refuses.
const OFF_MATRIX: bool = !(cfg!(all(target_os = "linux", target_arch = "x86_64"))
    || cfg!(all(target_os = "macos", target_arch = "aarch64")));

/// One build of a fixture with the codegen report: (exited 0, stderr).
fn build(name: &str) -> (bool, String) {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("cluster_stability")
        .join(format!(
            "{name}-{}-{}",
            std::process::id(),
            CALLS.fetch_add(1, Ordering::Relaxed)
        ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch directory");
    std::fs::copy(fixture(name), dir.join("p.lu")).expect("copy the fixture");
    let out = Command::new(lane_exit::wolf())
        .current_dir(&dir)
        .args([
            "build",
            "--release",
            "--emit=llvm-ir",
            "--codegen-report",
            "p.lu",
            "-o",
            "p.ll",
        ])
        .output()
        .expect("wolf runs");
    (
        out.status.success(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

/// (function -> cluster, call edges) from one build's codegen report. On
/// the matrix the build must succeed; off it, the one failure accepted is
/// the backend's refusal of the host, after the report was printed whole.
fn read_report(name: &str, succeeded: bool, off_matrix: bool, stderr: &str) -> Report {
    if off_matrix && !succeeded {
        assert!(
            stderr.contains("this host cannot run the release tier"),
            "{name}: off the release tier's matrix only the host refusal may stop the build: {stderr}"
        );
    } else {
        assert!(succeeded, "{name}: {stderr}");
    }
    assert!(
        stderr
            .lines()
            .any(|l| l.trim_start().starts_with("whole-program:")),
        "{name}: the codegen report did not finish:\n{stderr}"
    );
    let mut owner = BTreeMap::new();
    let mut edges = BTreeSet::new();
    for line in stderr.lines() {
        if let Some(rest) = line.strip_prefix("cluster ") {
            let unit = rest.split_whitespace().next().unwrap_or("").to_string();
            let members = rest
                .split("members=[")
                .nth(1)
                .and_then(|m| m.split(']').next())
                .unwrap_or("");
            for m in members.split(',').filter(|m| !m.is_empty()) {
                owner.insert(m.to_string(), unit.clone());
            }
        } else if let Some(rest) = line.strip_prefix("fn ") {
            let caller = rest.split_whitespace().next().unwrap_or("").to_string();
            let calls = rest
                .split("calls=[")
                .nth(1)
                .and_then(|c| c.split(']').next())
                .unwrap_or("");
            for c in calls.split(',').filter(|c| !c.is_empty()) {
                let callee = c.rsplit_once('@').map_or(c, |(n, _)| n);
                edges.insert((caller.clone(), callee.to_string()));
            }
        }
    }
    assert!(!owner.is_empty(), "{name}: no cluster lines in\n{stderr}");
    (owner, edges)
}

fn report(name: &str) -> Report {
    let (succeeded, stderr) = build(name);
    if OFF_MATRIX && !succeeded {
        eprintln!("{name}: the release tier refused this host after the report; read from it");
    }
    read_report(name, succeeded, OFF_MATRIX, &stderr)
}

/// The cycle's small `mut` helpers. One the release inliner took into
/// every caller (wolf-lang#978) is no longer a function, so it is in no
/// cluster: its code is in its callers' units by construction.
const HELPERS: &[&str] = &["peek", "skip"];

fn units_of_hot(owner: &BTreeMap<String, String>) -> BTreeSet<&str> {
    HOT.iter()
        .filter_map(|h| match owner.get(*h) {
            Some(unit) => Some(unit.as_str()),
            None if HELPERS.contains(h) => None,
            None => panic!("{h} is in no cluster"),
        })
        .collect()
}

#[test]
fn an_added_function_keeps_the_hot_cycle_in_one_unit() {
    let (base, _) = report("base.lu");
    let (added, _) = report("added.lu");
    assert_eq!(
        units_of_hot(&base).len(),
        1,
        "base.lu splits the cycle: {base:?}"
    );
    assert_eq!(
        units_of_hot(&added).len(),
        1,
        "added.lu splits the cycle: {added:?}"
    );
}

/// The cycle's own decisions: every call out of one of its functions keeps
/// its same-unit status.
#[test]
fn an_added_function_moves_no_call_out_of_the_hot_cycle() {
    let (base, base_edges) = report("base.lu");
    let (added, _) = report("added.lu");
    let moved: Vec<&(String, String)> = base_edges
        .iter()
        .filter(|(a, _)| HOT.contains(&a.as_str()))
        .filter(|(a, b)| (base[a] == base[b]) != (added[a] == added[b]))
        .collect();
    assert!(moved.is_empty(), "moved: {moved:?}");
}

/// The rest of the program: at most a tenth of the call edges between
/// `base.lu`'s functions change whether caller and callee share a unit
/// (a group may still move when the one added beside it takes its place).
#[test]
fn an_added_function_moves_few_call_edges_between_units() {
    let (base, base_edges) = report("base.lu");
    let (added, added_edges) = report("added.lu");
    let common: Vec<&(String, String)> = base_edges
        .intersection(&added_edges)
        .filter(|(a, b)| {
            base.contains_key(a)
                && base.contains_key(b)
                && added.contains_key(a)
                && added.contains_key(b)
        })
        .collect();
    let moved: Vec<&&(String, String)> = common
        .iter()
        .filter(|(a, b)| (base[a] == base[b]) != (added[a] == added[b]))
        .collect();
    eprintln!(
        "cluster-stability: {} of {} call edges moved",
        moved.len(),
        common.len()
    );
    assert!(
        moved.len() * 10 <= common.len(),
        "{} of {} call edges changed whether caller and callee share a unit: {moved:?}",
        moved.len(),
        common.len()
    );
}

/// The refused build's report reads as the same partition: what an off-matrix
/// host checks is what the matrix checks.
#[test]
fn a_host_refusal_after_the_report_reads_as_the_same_partition() {
    let (succeeded, stderr) = build("base.lu");
    let here = read_report("base.lu", succeeded, OFF_MATRIX, &stderr);
    let refused = if succeeded {
        format!("{stderr}wolf build: {REFUSAL}\n")
    } else {
        stderr
    };
    assert_eq!(read_report("base.lu", false, true, &refused), here);
}

/// Off the matrix, any other failure is a failure.
#[test]
#[should_panic(expected = "only the host refusal may stop the build")]
fn off_the_matrix_a_compile_error_is_not_read_as_a_report() {
    read_report(
        "base.lu",
        false,
        true,
        "error[E0301]: cannot find `x`\nwolf build: the package does not compile\n",
    );
}

/// On the matrix, even the host refusal is a failure.
#[test]
#[should_panic(expected = "base.lu: wolf build:")]
fn on_the_matrix_a_refused_build_fails() {
    read_report("base.lu", false, false, &format!("wolf build: {REFUSAL}\n"));
}

/// The backend's refusal of a host the release tier does not target, as
/// `wolf_codegen_llvm` words it.
const REFUSAL: &str = "this host cannot run the release tier: the release tier targets \
                       linux/x86-64 and macOS/aarch64";
