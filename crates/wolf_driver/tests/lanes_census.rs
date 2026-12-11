//! wolf-lang#1366, wolf-lang#1369: every test under `crates/wolf_driver/tests`
//! goes through the one shared module, `lane_exit`, for the three things a
//! gate could otherwise do on its own and get wrong:
//!
//! - **C1** the `wolf` binary: only `lane_exit::wolf()`, which builds the
//!   runtime archive beside it first, once per test process tree. A test that
//!   reads `CARGO_BIN_EXE_wolf` itself can run native or release with no
//!   archive and read the refusal as a skip (#1366).
//! - **C2** the runtime build: only `lane_exit`. A test that runs
//!   `cargo build -p wolf_rt` itself replaces the archive while other tests
//!   read it (#1369); even a build that compiles nothing replaces it.
//! - **C3** the skip: only `lane_exit::skipped`, which fails a refused
//!   machine unless the run names it (`WOLF_TEST_SKIP`) and counts every
//!   skip. `environment_refusal` was the old judge and skipped by default.
//! - **C4** `WOLF_TEST_NATIVE_REQUIRE`: read by `lane_exit` alone.
//! - **C5** the backend's named platform refusals (`cannot run the release
//!   tier`, `release tier targets`, `native codegen targets`, `cannot run
//!   the native tier`): matched by `lane_exit` alone, against the host, so
//!   a platform skip is counted and never a test's own guess.
//!
//! Every `*.rs` under `tests/` is read but `fixtures/` (programs and
//! harnesses the tests compile), `lane_exit/` (the module itself) and this
//! file. Comment lines (`//` after indentation) are not read. The
//! exceptions are by file and rule, each with its reason, printed on every
//! run; an exception whose file no longer matches its rule fails, so the
//! list cannot go stale.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};

struct Rule {
    id: &'static str,
    what: &'static str,
    needles: &'static [&'static str],
}

const RULES: &[Rule] = &[
    Rule {
        id: "C1",
        what: "gets `wolf` itself; use `lane_exit::wolf()`",
        needles: &["CARGO_BIN_EXE_wolf"],
    },
    Rule {
        id: "C2",
        what: "builds the runtime itself; use `lane_exit::runtime()`",
        needles: &["\"wolf_rt\""],
    },
    Rule {
        id: "C3",
        what: "judges a refusal itself; use `lane_exit::skipped()`",
        needles: &["environment_refusal"],
    },
    Rule {
        id: "C4",
        what: "reads WOLF_TEST_NATIVE_REQUIRE itself; `lane_exit` decides",
        needles: &["WOLF_TEST_NATIVE_REQUIRE"],
    },
    Rule {
        id: "C5",
        what: "matches a platform refusal itself; `lane_exit::skipped()` decides",
        needles: &[
            "cannot run the release tier",
            "release tier targets",
            "cannot run the native tier",
            "native codegen targets",
        ],
    },
];

/// (file under `tests/`, rule, why the file may match it).
const EXCEPTIONS: &[(&str, &str, &str)] = &[
    (
        "payload_emitted.rs",
        "C2",
        "its instrumented runtime (`--features payload-observe`) is built in a target \
         directory of its own and never placed beside `wolf`",
    ),
    (
        "cluster_stability.rs",
        "C5",
        "off the release tier's hosts the refusal is the outcome it asserts, after the \
         codegen report it reads; no row is skipped",
    ),
    (
        "one_unit.rs",
        "C5",
        "off the release tier's hosts a refused build is the outcome its report row \
         accepts, after the report it reads; no row is skipped",
    ),
    (
        "lane_exit_helper.rs",
        "C5",
        "the module's own test hands it the refusal texts",
    ),
];

/// Files read: at trunk 1901a9dd there were 237. Far fewer means the walk
/// is broken, and an empty census must never pass.
const AT_LEAST: usize = 200;

fn tests_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests")
}

fn walk(dir: &Path, root: &Path, out: &mut Vec<PathBuf>) {
    let mut entries: Vec<PathBuf> = std::fs::read_dir(dir)
        .unwrap_or_else(|e| panic!("read {}: {e}", dir.display()))
        .map(|e| e.expect("directory entry").path())
        .collect();
    entries.sort();
    for p in entries {
        let rel = p.strip_prefix(root).expect("under tests/");
        let first = rel.components().next().map(|c| c.as_os_str());
        if p.is_dir() {
            if first == Some(OsStr::new("fixtures")) || first == Some(OsStr::new("lane_exit")) {
                continue;
            }
            walk(&p, root, out);
        } else if p.extension().is_some_and(|x| x == "rs") && rel != Path::new("lanes_census.rs") {
            out.push(p);
        }
    }
}

/// `rel` with `/` separators, as the exceptions spell it.
fn slash(rel: &Path) -> String {
    rel.components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join("/")
}

#[test]
fn every_test_goes_through_lane_exit() {
    let root = tests_dir();
    let mut files = Vec::new();
    walk(&root, &root, &mut files);
    assert!(
        files.len() >= AT_LEAST,
        "the census read {} files under {}; at least {AT_LEAST} are expected",
        files.len(),
        root.display()
    );
    // rule id -> (files, lines), and every finding.
    let mut per_rule: Vec<(usize, usize)> = vec![(0, 0); RULES.len()];
    let mut findings: Vec<String> = Vec::new();
    let mut excepted_hits: Vec<(String, &str)> = Vec::new();
    for path in &files {
        let rel = slash(path.strip_prefix(&root).unwrap());
        let text = std::fs::read_to_string(path)
            .unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
        for (r, rule) in RULES.iter().enumerate() {
            let excepted = EXCEPTIONS
                .iter()
                .any(|(f, id, _)| *f == rel && *id == rule.id);
            let mut lines = 0;
            for (n, line) in text.lines().enumerate() {
                if line.trim_start().starts_with("//") {
                    continue;
                }
                if rule.needles.iter().any(|w| line.contains(w)) {
                    lines += 1;
                    if !excepted {
                        findings.push(format!(
                            "{rel}:{}: {} {}: {}",
                            n + 1,
                            rule.id,
                            rule.what,
                            line.trim()
                        ));
                    }
                }
            }
            if lines > 0 {
                if excepted {
                    excepted_hits.push((rel.clone(), rule.id));
                } else {
                    per_rule[r].0 += 1;
                    per_rule[r].1 += lines;
                }
            }
        }
    }
    let mut report = format!(
        "lanes census: {} files read under {} (fixtures/ and lane_exit/ not read)\n",
        files.len(),
        root.display()
    );
    for (rule, (f, l)) in RULES.iter().zip(&per_rule) {
        report += &format!("  {} {f:>3} files {l:>4} lines: {}\n", rule.id, rule.what);
    }
    for (file, id, why) in EXCEPTIONS {
        report += &format!("  excepted {id} {file}: {why}\n");
    }
    println!("{report}");
    let stale: Vec<String> = EXCEPTIONS
        .iter()
        .filter(|(f, id, _)| !excepted_hits.iter().any(|(hf, hid)| hf == f && hid == id))
        .map(|(f, id, _)| format!("{f} ({id})"))
        .collect();
    assert!(
        stale.is_empty(),
        "{report}exceptions whose file no longer matches the rule (remove them): {}",
        stale.join(", ")
    );
    assert!(
        findings.is_empty(),
        "{report}{} line(s) bypass lane_exit (wolf-lang#1366, wolf-lang#1369):\n{}",
        findings.len(),
        findings.join("\n")
    );
}
