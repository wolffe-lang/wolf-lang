//! wolf-lang#1366, wolf-lang#1369, wolf-lang#1568: every test under
//! `crates/wolf_driver/tests` goes through the one shared module,
//! `lane_exit`, for the things a gate could otherwise do on its own and get
//! wrong:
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
//! - **C6** the reference interpreter: found only by `lane_exit::lupin()`,
//!   which counts every run without one. A finder of a test's own returned
//!   early and cargo said `ok`, so a job with no interpreter read as if it
//!   had compared the two (#1568).
//! - **C7** a `SKIP` line of a test's own: `lane_exit::absent()` says it and
//!   counts it. Cargo captures what a passing test prints, so a line the
//!   test prints itself is seen by nobody. The one place for the word is
//!   just after `lane_exit::skipped`, which has counted the skip already.
//! - **C8** copy an executable through `lane_exit::place`, not in the
//!   test process. Another test thread's fork can keep a writable
//!   descriptor alive across the copy's return (wolf-lang#928). Known
//!   raw copies of source and data are reviewed and counted by line.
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
    Rule {
        id: "C6",
        what: "finds the interpreter itself; use `lane_exit::lupin()`",
        needles: &[
            "\"LUPIN\"",
            "target/release/lupin",
            "WOLF_PAIRING_REQUIRE_SIBLING",
        ],
    },
    Rule {
        id: "C7",
        what: "prints a skip nobody counts; use `lane_exit::absent()`",
        needles: &["\"SKIP"],
    },
    Rule {
        id: "C8",
        what: "copies in-process; use `lane_exit::place()` for executables",
        needles: &["fs::copy(", "fs::copy;", "fs::copy as ", "io::copy("],
    },
];

/// Reviewed copies of source and data, matched against the whole call
/// including its arguments. A match consumes exactly one entry, so a
/// second copy in the same file is not exempt.
const DATA_COPIES: &str = r#"
asm_link.rs	std::fs::copy(fixture(from, name), dir.join(to))
assembler_select.rs	std::fs::copy(source_path, dir.join(&name))
atomic_disasm.rs	std::fs::copy(fixture(f), dir.join(f))
atomic_witness.rs	std::fs::copy(&src, dir.join(row))
cap_ffi.rs	std::fs::copy(&src, &dst)
cap_reach.rs	std::fs::copy(&src, &dst)
checked_net_dials.rs	std::fs::copy(&src, &entry)
cluster_stability.rs	std::fs::copy(fixture(name), dir.join("p.lu"))
copy_write_lanes.rs	std::fs::copy( root().join("crates/wolf_driver/tests/fixtures/copy_write/witness.lu"), dir.join("main.lu"), )
ct_asm_witness.rs	std::fs::copy(corpus_kernel(kernel), &entry)
diagnostics_sweep_lanes.rs	std::fs::copy(src.join(f), dir.join(f))
doc_and_scripts.rs	std::fs::copy(&src, &dst)
enum_value.rs	std::fs::copy(root.join(module), dir.join("m/m.lu"))
enum_value.rs	std::fs::copy(root.join(format!("{case}.lu")), &entry)
freestanding_alloc.rs	std::fs::copy(fixture("freestanding_alloc", f), dir.join(f))
freestanding_alloc.rs	std::fs::copy(fixture("freestanding", "kmain.lu"), plain.join("kmain.lu"))
freestanding_cpus.rs	std::fs::copy(fixture("freestanding_cpus", name), dir.join(name))
freestanding_cpus.rs	std::fs::copy(fixture("freestanding_cpus", "slot.S"), dir.join("slot.S"))
freestanding_cpus.rs	std::fs::copy(fixture("freestanding_cpus", manifest), dir.join("wolf.pkg"))
freestanding_interrupt.rs	std::fs::copy(fixture(name), dir.join(name))
freestanding_target.rs	std::fs::copy(fixture(name), &dst)
freestanding_threads.rs	std::fs::copy(fixture(from, name), dir.join(name))
freestanding_threads.rs	std::fs::copy( fixture("freestanding_threads", "kmain_pair_only.lu"), dir.join("kmain_pair_only.lu"), )
fs_gaps_lanes.rs	std::fs::copy(&entry, &local)
incremental.rs	std::fs::copy(&hello, dir.join("hello.lu"))
int_ptr_lanes.rs	std::fs::copy(fixture("freestanding_device", "kmain_device.lu"), &src)
kill_park_lanes.rs	std::fs::copy(fixture(name), d.join("main.lu"))
mem_lowering_once.rs	std::fs::copy(&src, &entry)
mul_wide_disasm.rs	std::fs::copy(fixture(f), dir.join(f))
net_connect_start_lanes.rs	std::fs::copy(&src, &entry)
one_unit.rs	std::fs::copy(src, dir.join("p.lu"))
payload_emitted.rs	std::fs::copy(fixture("main.lu"), directory.join("main.lu"))
pkg.rs	std::fs::copy(&src, &dst)
pkg.rs	std::fs::copy(logd.join("log"), mock.join("log"))
pkg.rs	std::fs::copy(logd.join("log.head"), mock.join("log.head"))
raw_align_ir.rs	std::fs::copy(src, dir.join(name))
shr_range_lanes.rs	std::fs::copy(fixture(name), dir.join(name))
spawn_errno_lanes.rs	std::fs::copy( Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/spawn_errno/main.lu"), d.join("main.lu"), )
spawn_noexec_lanes.rs	std::fs::copy( Path::new(env!("CARGO_MANIFEST_DIR")) .join("tests/fixtures/spawn_noexec") .join(format!("{fixture}.lu")), d.join("main.lu"), )
spawn_path_errno_lanes.rs	std::fs::copy( Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/spawn_path_errno/main.lu"), d.join("main.lu"), )
stale_global_lanes.rs	std::fs::copy(fixture("kernel/kmain_stale.lu"), &src)
static_lanes.rs	std::fs::copy( Path::new(env!("CARGO_MANIFEST_DIR")) .join("tests/fixtures/freestanding_static/hosted_sections.lu"), &entry, )
static_sections.rs	std::fs::copy(fixture(name), &dst)
strip_lanes.rs	std::fs::copy(src, dir.join("p.lu"))
test_truth_lanes.rs	std::fs::copy(&p, dir.join(p.file_name().expect("a name")))
token_inline_lanes.rs	std::fs::copy(fixture("early_return.lu"), dir.join("p.lu"))
token_inline_lanes.rs	std::fs::copy(fixture("holder.lu"), dir.join("p.lu"))
two_machines.rs	std::fs::copy(source, dir.join("main.lu"))
volatile_disasm.rs	std::fs::copy(fixture(f), dir.join(f))
"#;

fn executable_copy_hits(file: &str, text: &str) -> Vec<usize> {
    copies(file, text).0
}

/// The unreviewed copies in `text` (lines from 0), and the reviewed calls
/// of `file` that `text` no longer holds.
fn copies(file: &str, text: &str) -> (Vec<usize>, Vec<&'static str>) {
    let lines: Vec<_> = text.lines().collect();
    let mut allowance: Vec<_> = DATA_COPIES
        .lines()
        .filter_map(|l| l.split_once('\t'))
        .filter_map(|(f, line)| (f == file).then_some(line))
        .collect();
    let found = hits(rule("C8"), text)
        .into_iter()
        .filter(|&n| {
            if let Some(i) = allowance.iter().position(|call| {
                // Include everything before the closing parenthesis of
                // an allowed call, not just its first line.
                let mut code = lines[n..].iter().flat_map(|line| line.split_whitespace());
                let mut expected = call.split_whitespace().peekable();
                while let Some(word) = expected.next() {
                    if expected.peek().is_none() {
                        return code.next().is_some_and(|actual| actual.starts_with(word));
                    }
                    if code.next() != Some(word) {
                        return false;
                    }
                }
                false
            }) {
                allowance.swap_remove(i);
                false
            } else {
                true
            }
        })
        .collect();
    (found, allowance)
}

/// A reviewed call that has left its file would let an executable copy
/// spelled the same way in unread.
#[test]
fn every_reviewed_copy_is_still_in_its_file() {
    let mut files: Vec<_> = DATA_COPIES
        .lines()
        .filter_map(|l| l.split_once('\t'))
        .map(|(f, _)| f)
        .collect();
    files.dedup();
    assert_eq!(copies(files[0], "").1.len(), 1, "a missing call is seen");
    let stale: Vec<String> = files
        .into_iter()
        .flat_map(|f| {
            let text = std::fs::read_to_string(tests_dir().join(f))
                .unwrap_or_else(|e| panic!("read {f}: {e}"));
            copies(f, &text)
                .1
                .into_iter()
                .map(move |c| format!("{f}: {c}"))
        })
        .collect();
    assert!(
        stale.is_empty(),
        "reviewed copies no longer in their file (remove them):\n{}",
        stale.join("\n")
    );
}

#[test]
fn an_unreviewed_executable_copy_is_seen_even_in_a_file_with_a_data_copy() {
    let file = "spawn_noexec_lanes.rs";
    let data = DATA_COPIES
        .lines()
        .filter_map(|line| line.split_once('\t'))
        .find(|(f, _)| *f == file)
        .unwrap()
        .1;
    let source =
        format!("{data};\nstd::fs::copy(from, program)?;\nCommand::new(program).status()?;");
    assert_eq!(executable_copy_hits(file, &source), [1]);
    assert_eq!(
        executable_copy_hits(file, &format!("{data};\n{data};")),
        [1]
    );
    assert_eq!(
        executable_copy_hits(file, "std::fs::copy(\n    from, program,\n)?;"),
        [0]
    );
    assert_eq!(
        executable_copy_hits(file, "std::io::copy(&mut from, &mut program)?;"),
        [0]
    );
    assert!(executable_copy_hits(file, "lane_exit::place(from, program, &mut || {})?;").is_empty());
}

/// How far above a `SKIP` text the call that counted it may stand (C7).
const COUNTED_ABOVE: usize = 8;

/// The lines of `text` (from 0) that match `rule`. Comments are not read.
fn hits(rule: &Rule, text: &str) -> Vec<usize> {
    let lines: Vec<&str> = text.lines().collect();
    (0..lines.len())
        .filter(|&n| {
            let line = lines[n];
            !line.trim_start().starts_with("//") && rule.needles.iter().any(|w| line.contains(w))
        })
        .filter(|&n| {
            rule.id != "C7"
                || !lines[n.saturating_sub(COUNTED_ABOVE)..n]
                    .iter()
                    .any(|l| l.contains("skipped("))
        })
        .collect()
}

fn rule(id: &str) -> &'static Rule {
    RULES.iter().find(|r| r.id == id).expect("a rule")
}

/// The finder 95 files held a copy of, as it stood, and the quiet return.
#[test]
fn a_finder_of_a_tests_own_is_seen() {
    let own = r#"
fn sibling_lupin() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("LUPIN") {
        return Some(PathBuf::from(p));
    }
    let candidate = dir.join("../wolf-interp/target/release/lupin");
    None
}
// LUPIN is read by "LUPIN" in this comment only
"#;
    assert_eq!(hits(rule("C6"), own), [2, 5]);
    let shared = "let Some(lupin) = lane_exit::lupin(Scope::Part) else { return };";
    assert!(hits(rule("C6"), shared).is_empty());
}

#[test]
fn a_skip_of_a_tests_own_is_seen_and_a_counted_one_is_not() {
    let own = "if tool.is_none() {\n    eprintln!(\"SKIP: no strace\");\n    return;\n}\n";
    assert_eq!(hits(rule("C7"), own), [1]);
    let counted =
        "if lane_exit::skipped(&out, flag, what) {\n    eprintln!(\"SKIP: {what}\");\n}\n";
    assert!(hits(rule("C7"), counted).is_empty());
    let far = format!(
        "lane_exit::skipped(&out, flag, what);\n{}{own}",
        "\n".repeat(COUNTED_ABOVE)
    );
    assert_eq!(hits(rule("C7"), &far).len(), 1, "the call is too far above");
}

#[test]
fn the_historical_compiler_and_shim_copies_are_seen() {
    for file in [
        "cimport.rs",
        "std_root.rs",
        "linker_default.rs",
        "linker_note.rs",
    ] {
        assert_eq!(
            executable_copy_hits(file, "std::fs::copy(wolf(), &exe).unwrap();"),
            [0]
        );
    }
    assert_eq!(
        executable_copy_hits(
            "env_argv_lanes.rs",
            "std::fs::copy(std::env::current_exe().unwrap(), &shim).unwrap();"
        ),
        [0]
    );
}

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
    (
        "skip_lanes.rs",
        "C6",
        "the module's own test sets the variables it is held to",
    ),
    (
        "test_truth_lanes.rs",
        "C7",
        "the word is what its wolf programs print, and `wolf test` is held to showing it",
    ),
    (
        "filesystem_stream_lanes.rs",
        "C7",
        "its wolf programs print the line, and the test that reads it counts the skip",
    ),
    (
        "support/oracle_gate.rs",
        "C7",
        "it prints the DWARF recorder's line, and `lane_exit` counts the skip beside it",
    ),
    (
        "host_entries_abi.rs",
        "C7",
        "it reads the lines its C program prints, and counts them",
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
            let found = if rule.id == "C8" {
                executable_copy_hits(&rel, &text)
            } else {
                hits(rule, &text)
            };
            let lines = found.len();
            if !excepted {
                for n in found {
                    findings.push(format!(
                        "{rel}:{}: {} {}: {}",
                        n + 1,
                        rule.id,
                        rule.what,
                        text.lines().nth(n).unwrap_or("").trim()
                    ));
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
        "{report}{} line(s) bypass lane_exit (wolf-lang#1366, wolf-lang#1369, wolf-lang#1568, wolf-lang#928):\n{}",
        findings.len(),
        findings.join("\n")
    );
}
