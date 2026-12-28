//! Repo automation (`cargo xtask <command>`). CI-shaped: pure, exit-code
//! driven — the CI workflows are thin wrappers over these commands.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::time::Instant;

use xtask::corpus::{self, Directives};
use xtask::release::{self as rel, ReadBack};
use xtask::stats;

mod bench_review;
mod bench_t1;
mod ritual;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("ci") => ci(&args[1..]),
        Some("deps-check") => deps_check(),
        Some("corpus") => corpus_cmd(&args[1..]),
        Some("abi-check") => abi_check(),
        Some("debug-check") => debug_check(),
        Some("midend-rate") => midend_rate(),
        Some("install") => {
            // `cargo xtask install [DIR]` — the two-artifact install: the
            // driver locates libwolf_rt.a NEXT TO the `wolf` binary (or via
            // WOLF_RT_LIB), so the binary never travels alone.
            let dest = args
                .get(1)
                .map(std::path::PathBuf::from)
                .unwrap_or_else(|| {
                    let home = std::env::var_os("HOME").expect("HOME unset");
                    std::path::Path::new(&home).join(".local/bin")
                });
            assert!(
                run_ok(
                    "cargo",
                    &[
                        "build",
                        "--release",
                        "-p",
                        "wolf_driver",
                        "-p",
                        "wolf_rt",
                        "-p",
                        "wolf_cimport"
                    ]
                ),
                "release build failed"
            );
            std::fs::create_dir_all(&dest).expect("create install dir");
            // The importer worker installs beside `wolf`, which is
            // exactly where `wolf` looks for it (`71817eb`).
            // Names are the host's (wolf-lang#207): `wolf.exe` + `wolf_rt.lib`
            // + `wolf-cimport-worker.exe` on windows.
            let exe = std::env::consts::EXE_SUFFIX;
            let files = [
                format!("wolf{exe}"),
                if cfg!(windows) {
                    "wolf_rt.lib".to_string()
                } else {
                    "libwolf_rt.a".to_string()
                },
                format!("wolf-cimport-worker{exe}"),
            ];
            for f in &files {
                let from = xtask::wolf_bin::release(f);
                let to = dest.join(f);
                // unlink first: a running `wolf lsp` holds the old inode
                // (ETXTBSY on in-place copy); the unlinked file lives on
                // for its holders and the new one takes the name.
                let _ = std::fs::remove_file(&to);
                std::fs::copy(&from, &to)
                    .unwrap_or_else(|e| panic!("copy {f} -> {}: {e}", to.display()));
            }
            println!(
                "install: wolf + libwolf_rt.a + wolf-cimport-worker -> {}",
                dest.display()
            );
            ExitCode::SUCCESS
        }
        Some("bench") => bench_cmd(&args[1..]),
        Some("bench-gates") => bench_t1::bench_gates(&args[1..]),
        Some("fuzz-smoke") => fuzz_smoke(),
        Some("fmt-fuzz") => fmt_fuzz(&args[1..]),
        Some("dist") => dist(),
        Some("dist-rt") => dist_rt(&args[1..]),
        Some("release-readback") => release_readback_cmd(&args[1..]),
        Some("rt-none") => match rt_none() {
            Ok(_) => ExitCode::SUCCESS,
            Err(()) => ExitCode::FAILURE,
        },
        Some("release-notes") => release_notes_cmd(&args[1..]),
        Some("spec-extract") => spec_extract(args.iter().any(|a| a == "--check")),
        Some("conformance") => conformance_cmd(&args[1..]),
        Some("differ") => differ_cmd(&args[1..]),
        Some("lane-coverage") => lane_coverage_cmd(&args[1..]),
        Some("print-gate") => print_gate(),
        Some("diag-catalog") => diag_catalog(args.iter().any(|a| a == "--check")),
        Some("doc-catalog") => doc_catalog(args.iter().any(|a| a == "--check")),
        Some("fmt-lu") => fmt_lu(),
        Some("fmt-fixpoint") => fmt_fixpoint(&args[1..]),
        Some("peel") => peel_cmd(&args[1..]),
        Some("audit-surface") => audit_surface(),
        Some("prelude-diff") => prelude_diff_cmd(&args[1..]),
        Some("lanes-ledger") => match xtask::lanes_ledger::cmd(&args[1..]) {
            Ok(report) => {
                eprint!("{report}");
                ExitCode::SUCCESS
            }
            Err(why) => {
                eprintln!("{why}");
                ExitCode::FAILURE
            }
        },
        _ => {
            eprintln!(
                "usage: cargo xtask <ci [--shard <name>] [--plan]|deps-check|corpus|peel|bench|bench-gates|fuzz-smoke|fmt-fuzz|dist|dist-rt|release-readback|release-notes|spec-extract|conformance|differ|lane-coverage|print-gate|diag-catalog|doc-catalog|fmt-lu|fmt-fixpoint|audit-surface|midend-rate|prelude-diff>"
            );
            eprintln!(
                "       cargo xtask release-notes <TAG> [--out FILE]\n\
                 \x20                        (the CHANGELOG entry for a tag — release.yml's\n\
                 \x20                        `gh release create --notes-file`, #214)"
            );
            eprintln!(
                "       cargo xtask lane-coverage [--json]   (the [proto.cmp.coverage] gate)"
            );
            eprintln!(
                "       cargo xtask lanes-ledger DIR [--refuse-skips] [--require=native,release|served]\n\
                 \x20                        [--skips=FILE]\n\
                 \x20                        (the rows the driver tests ran and skipped per machine,\n\
                 \x20                        and the tests that did nothing, by name, from\n\
                 \x20                        WOLF_TEST_LEDGER=DIR, #1366, #1568)"
            );
            eprintln!(
                "       cargo xtask prelude-diff <tagA> <tagB> [--markdown]\n\
                 \x20                        (prelude names added/removed between two revisions —\n\
                 \x20                        the CHANGELOG's bump-the-pin list, #586)"
            );
            eprintln!(
                "       cargo xtask peel [FILTER] [--all]    (reasons BEHIND the lowering ledger's\n                                             refusals — the contract-author's lens)"
            );
            eprintln!(
                "       cargo xtask bench --track=<runtime|compile|t1|irvolume> [--runs=N] [--out=FILE]"
            );
            eprintln!("                         [--kernels=a,b]   (t1 only)");
            eprintln!(
                "       cargo xtask bench diff <baseline.jsonl> <candidate.jsonl> [--gate [--reviewed]]"
            );
            eprintln!("       cargo xtask bench gate <t1.jsonl>    (the M2 verdict, nightly)");
            eprintln!("       cargo xtask bench ritual [--out-dir=DIR] [--dry-run]");
            eprintln!(
                "                         (the s44 nightly, codified: quiet check, conditions,\n\
                 \x20                        run, gate, tick ledger, bench-data append)"
            );
            eprintln!(
                "       cargo xtask fmt-fuzz [--ci] [--seconds=N] [--seed=N] [--cases=N] [--out=DIR]"
            );
            eprintln!(
                "                            [--expect=N] [--allow-open] [--file=PATH] [--triage=DIR]"
            );
            ExitCode::from(2)
        }
    }
}

/// fmt-check + clippy (deny warnings) + tests + graph law + corpus.
/// The gauntlet's steps, in the fixed order every host runs them.
const CI_STEPS: &[(&str, &[&str])] = &[
    ("fmt", &["fmt", "--all", "--check"]),
    // wolf-lang#825 (wolf-lang#809): `wolf fmt` is a fixed point over the corpus
    // and the std it ships. Second, before the tests: a formatter that
    // is not idempotent is named by its own gate, not by whichever
    // property test reaches the file first.
    ("fmt-fixpoint", &["xtask", "fmt-fixpoint"]),
    (
        "clippy",
        &[
            "clippy",
            "--workspace",
            "--all-targets",
            "--",
            "-D",
            "warnings",
        ],
    ),
    // wolf-lang#592: the freestanding runtime archive, before the tests that link
    // it (`freestanding_alloc`). A toolchain without the
    // x86_64-unknown-none target skips LOUDLY, unless
    // WOLF_RT_NONE_REQUIRE=1 (every CI job sets it).
    ("rt-none", &["xtask", "rt-none"]),
    ("test", &["test", "--workspace"]),
    // A default workspace test does not enable test-only runtime counters.
    (
        "payload-observer",
        &[
            "test",
            "--locked",
            "-p",
            "wolf_rt",
            "--features",
            "payload-observe",
            "--test",
            "payload_observer",
            "--no-fail-fast",
        ],
    ),
    // The checked machine's observer replaces derived value clones, so the
    // whole memory crate runs with it, not only the observation controls.
    (
        "payload-checked",
        &[
            "test",
            "--locked",
            "-p",
            "wolf_mem",
            "--features",
            "payload-observe",
            "--no-fail-fast",
        ],
    ),
    // Native and release objects linked against an instrumented runtime;
    // the harness reads its host scope from the observation inventory.
    (
        "payload-emitted",
        &[
            "test",
            "--locked",
            "-p",
            "wolf_driver",
            "--features",
            "payload-observe",
            "--test",
            "payload_emitted",
            "--no-fail-fast",
            "--",
            "--test-threads=1",
        ],
    ),
    // `fuzz/` is deliberately NOT a workspace member (it needs
    // nightly to *build*), so `--workspace` never type-checks it and
    // a field added to a shared struct stayed green here and went
    // red on CI. Checking costs seconds and needs only stable.
    (
        "fuzz-check",
        &["check", "--manifest-path", "fuzz/Cargo.toml"],
    ),
    ("deps-check", &["xtask", "deps-check"]),
    ("corpus", &["xtask", "corpus"]),
    ("abi-check", &["xtask", "abi-check"]),
    ("debug-check", &["xtask", "debug-check"]),
    ("midend-rate", &["xtask", "midend-rate"]),
    // `8e6216b`: the DETERMINISTIC bench gates only (IR volume ratchet +
    // vectorization witnesses). Wall-derived M2 numbers are nightly
    // and report-only — D5, and this sprint is where that line got
    // drawn on purpose rather than by accident.
    ("bench-gates", &["xtask", "bench-gates"]),
    ("spec-extract", &["xtask", "spec-extract", "--check"]),
    ("conformance", &["xtask", "conformance"]),
    ("print-gate", &["xtask", "print-gate"]),
    ("diag-catalog", &["xtask", "diag-catalog", "--check"]),
    ("doc-catalog", &["xtask", "doc-catalog", "--check"]),
    ("fmt-lu", &["xtask", "fmt-lu"]),
    ("fmt-fuzz", &["xtask", "fmt-fuzz", "--ci"]),
    ("audit-surface", &["xtask", "audit-surface"]),
    // The release archive is public-facing product: staging it in
    // CI keeps a broken manifest from reaching a release page again
    // (it did once — the archive shipped without the runtime lib,
    // and a later license edit made staging panic outright).
    ("dist-smoke", &["xtask", "dist"]),
    ("differ-self", &["xtask", "differ", "--self"]),
    // `f58da21`: what the differential actually covers, gated. The
    // release-parity floor keeps two tiers compared on a file set
    // that may not shrink; this keeps the file set itself from
    // shrinking under all three lanes at once.
    ("lane-coverage", &["xtask", "lane-coverage"]),
];

/// The gauntlet's shards (wolf-lang#505): the macOS native gauntlet runs one
/// shard per job, the linux job runs every step in one process. The
/// key is a function of the STEP NAME alone, so a failure names the
/// same shard twice and the matrix cannot drift from the list above;
/// `ci_shards_partition_the_steps` proves every step is in exactly
/// one shard. The cut follows the measurement of trunk's last six
/// macOS runs (e0466d7c..abf4e5cf, 2026-10-01): `test` 456–744 s and
/// `lane-coverage` 510–594 s were 70–73 % of a 21–30 min job, `corpus`
/// 91–160 s and `dist-smoke` 74–146 s most of the rest, the other
/// seventeen steps under 90 s together.
const CI_SHARDS: &[(&str, &[&str])] = &[
    (
        "build",
        &[
            "fmt",
            "fmt-fixpoint",
            "clippy",
            "rt-none",
            "test",
            "payload-observer",
            "payload-checked",
            "payload-emitted",
            "fuzz-check",
            "deps-check",
        ],
    ),
    (
        "gates",
        &[
            "corpus",
            "abi-check",
            "debug-check",
            "midend-rate",
            "bench-gates",
            "spec-extract",
            "conformance",
            "print-gate",
            "diag-catalog",
            "doc-catalog",
            "fmt-lu",
            "fmt-fuzz",
            "audit-surface",
            "dist-smoke",
            "differ-self",
        ],
    ),
    ("coverage", &["lane-coverage"]),
];

/// `cargo xtask ci [--shard <name>] [--plan]`. With no shard, every
/// step; with one, that shard's steps and nothing else. An unknown
/// shard is an error, never "everything" — a shard that silently ran
/// the whole gauntlet would be a fast-looking pass of the thing being
/// sharded (the wolf-interp#148 lesson). `--plan` prints the shard key and exits.
fn ci(args: &[String]) -> ExitCode {
    let mut shard: Option<&str> = None;
    let mut plan = false;
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--plan" => plan = true,
            "--shard" => match it.next() {
                Some(s) => shard = Some(s.as_str()),
                None => {
                    eprintln!("usage: cargo xtask ci [--shard <build|gates|coverage>] [--plan]");
                    return ExitCode::FAILURE;
                }
            },
            other => {
                eprintln!("xtask ci: unknown argument `{other}`");
                eprintln!("usage: cargo xtask ci [--shard <build|gates|coverage>] [--plan]");
                return ExitCode::FAILURE;
            }
        }
    }
    if plan {
        for (name, steps) in CI_SHARDS {
            eprintln!(
                "xtask ci: shard {name}: {} step(s): {}",
                steps.len(),
                steps.join(" ")
            );
        }
        eprintln!(
            "xtask ci: {} step(s) in {} shard(s)",
            CI_STEPS.len(),
            CI_SHARDS.len()
        );
    }
    let selected: Vec<&str> = match shard {
        None => CI_STEPS.iter().map(|(n, _)| *n).collect(),
        Some(s) => match CI_SHARDS.iter().find(|(n, _)| *n == s) {
            Some((_, steps)) => steps.to_vec(),
            None => {
                eprintln!(
                    "xtask ci: no shard named `{s}` (the shards are {})",
                    CI_SHARDS
                        .iter()
                        .map(|(n, _)| *n)
                        .collect::<Vec<_>>()
                        .join(", ")
                );
                return ExitCode::FAILURE;
            }
        },
    };
    if plan {
        return ExitCode::SUCCESS;
    }
    if let Some(s) = shard {
        eprintln!(
            "xtask ci: shard {s} runs {} of {} step(s): {}",
            selected.len(),
            CI_STEPS.len(),
            selected.join(" ")
        );
    }
    // wolf-lang#1568: what the tests reported `ok` and did not do.
    let mut did_nothing = 0;
    for (name, args) in CI_STEPS {
        if !selected.contains(name) {
            continue;
        }
        eprintln!("== xtask ci: {name}");
        let mut cmd = Command::new("cargo");
        cmd.args(*args);
        // wolf-lang#1366: the driver tests' ledger, fresh for this step; a
        // step in which a machine this host serves ran no row is refused.
        let ledger = (*name == "test").then(fresh_ledger_dir);
        if let Some(dir) = &ledger {
            cmd.env("WOLF_TEST_LEDGER", dir);
        }
        let ok = cmd.status().map(|s| s.success()).unwrap_or(false);
        if !ok {
            eprintln!("xtask ci: step `{name}` failed");
            return ExitCode::FAILURE;
        }
        if let Some(dir) = &ledger {
            match ledger_gate(dir) {
                Some(n) => did_nothing = n,
                None => {
                    eprintln!("xtask ci: step `{name}` failed: its ledger is refused");
                    return ExitCode::FAILURE;
                }
            }
        }
    }
    let but = match did_nothing {
        0 => String::new(),
        n => format!(", {n} test(s) did nothing (named under the test step)"),
    };
    match shard {
        Some(s) => eprintln!(
            "xtask ci: shard {s} green ({} step(s)){but}",
            selected.len()
        ),
        None => eprintln!("xtask ci: all steps green{but}"),
    }
    ExitCode::SUCCESS
}

/// A new, empty directory for one `test` step's lanes ledger, under the
/// target directory: `wolf-test-ledger/<unix seconds>-<pid>`.
fn fresh_ledger_dir() -> PathBuf {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let dir = xtask::wolf_bin::target_dir()
        .join("wolf-test-ledger")
        .join(format!("{secs}-{}", std::process::id()));
    std::fs::create_dir_all(&dir)
        .unwrap_or_else(|e| panic!("xtask ci: create {}: {e}", dir.display()));
    dir
}

/// The `test` step's ledger, printed, and refused (`None`) when a machine
/// this host serves ran no row (wolf-lang#1366). A machine's skips are
/// printed, not refused: `lane_exit` already failed every one the run did
/// not name. With `WOLF_TEST_SKIPS=<file>` the tests that skipped must be
/// the ones it lists, no more and no fewer (wolf-lang#1568); without it
/// they are named and the step passes. The answer is how many tests did
/// nothing.
fn ledger_gate(dir: &Path) -> Option<usize> {
    let sum = match xtask::lanes_ledger::read(dir) {
        Ok(sum) => sum,
        Err(e) => {
            eprintln!("xtask ci: {e}");
            return None;
        }
    };
    eprint!("{}", sum.render());
    eprintln!("  (ledger: {})", dir.display());
    let mut why = xtask::lanes_ledger::refusals(&sum, &xtask::lanes_ledger::served(), false);
    if let Some(list) = std::env::var_os("WOLF_TEST_SKIPS").filter(|v| !v.is_empty()) {
        match xtask::lanes_ledger::Skips::read(Path::new(&list)) {
            Ok(list) => why.extend(list.refusals(&sum)),
            Err(e) => why.push(e),
        }
    }
    for w in &why {
        eprintln!("xtask ci: refused: {w}");
    }
    why.is_empty().then(|| sum.did_nothing())
}

#[cfg(test)]
mod ci_shards {
    use super::{CI_SHARDS, CI_STEPS};

    #[test]
    fn ci_runs_checked_payload_observer() {
        let (_, args) = CI_STEPS
            .iter()
            .find(|(name, _)| *name == "payload-checked")
            .expect("checked payload controls must execute in the main gauntlet");
        assert_eq!(
            *args,
            &[
                "test",
                "--locked",
                "-p",
                "wolf_mem",
                "--features",
                "payload-observe",
                "--no-fail-fast"
            ]
        );
        assert!(
            CI_SHARDS
                .iter()
                .any(|(name, members)| *name == "build" && members.contains(&"payload-checked"))
        );
    }

    #[test]
    fn ci_runs_emitted_payload_observer() {
        let (_, args) = CI_STEPS
            .iter()
            .find(|(name, _)| *name == "payload-emitted")
            .expect("emitted payload controls must execute in the main gauntlet");
        assert_eq!(
            *args,
            &[
                "test",
                "--locked",
                "-p",
                "wolf_driver",
                "--features",
                "payload-observe",
                "--test",
                "payload_emitted",
                "--no-fail-fast",
                "--",
                "--test-threads=1"
            ]
        );
        assert!(
            CI_SHARDS
                .iter()
                .any(|(name, members)| *name == "build" && members.contains(&"payload-emitted"))
        );
    }

    #[test]
    fn ci_runs_payload_observer() {
        let (_, args) = CI_STEPS
            .iter()
            .find(|(name, _)| *name == "payload-observer")
            .expect("feature-gated payload rows must execute in the main gauntlet");
        assert_eq!(
            *args,
            &[
                "test",
                "--locked",
                "-p",
                "wolf_rt",
                "--features",
                "payload-observe",
                "--test",
                "payload_observer",
                "--no-fail-fast"
            ]
        );
        assert!(
            CI_SHARDS
                .iter()
                .any(|(name, members)| *name == "build" && members.contains(&"payload-observer"))
        );
    }

    /// Every step is in exactly one shard, every shard names only real
    /// steps, and a shard keeps the gauntlet's order — so three green
    /// shards are the one green gauntlet, by counting rather than by
    /// three greens (the wave-45 split rule).
    #[test]
    fn ci_shards_partition_the_steps() {
        let steps: Vec<&str> = CI_STEPS.iter().map(|(n, _)| *n).collect();
        let mut seen: Vec<&str> = Vec::new();
        for (shard, members) in CI_SHARDS {
            assert!(!members.is_empty(), "shard `{shard}` is empty");
            let mut last = None;
            for m in *members {
                let pos = steps
                    .iter()
                    .position(|s| s == m)
                    .unwrap_or_else(|| panic!("shard `{shard}` names `{m}`, which is not a step"));
                assert!(
                    last.is_none_or(|l| l < pos),
                    "shard `{shard}` lists `{m}` out of gauntlet order"
                );
                last = Some(pos);
                assert!(!seen.contains(m), "step `{m}` is in two shards");
                seen.push(m);
            }
        }
        let missing: Vec<&str> = steps
            .iter()
            .copied()
            .filter(|s| !seen.contains(s))
            .collect();
        assert!(missing.is_empty(), "step(s) in no shard: {missing:?}");
        assert_eq!(
            seen.len(),
            steps.len(),
            "{} shard members for {} steps",
            seen.len(),
            steps.len()
        );
    }
}

// ------------------------------------------------------------- abi-check --

/// `xtask abi-check` — the `6bfff9a` differential ABI gate (its embryo):
/// the fixed signature table compiled by the wolf backend AND the host
/// C compiler, round-tripped and bit-asserted. A named PR-CI step so
/// an ABI regression fails loudly under its own name, not somewhere
/// inside the workspace test wall.
fn abi_check() -> ExitCode {
    let ok = run_ok(
        "cargo",
        &[
            "test",
            "-p",
            "wolf_codegen_clif",
            "--test",
            "abi_check",
            "--quiet",
        ],
    );
    if ok {
        eprintln!("abi-check: signature table green against host cc");
        ExitCode::SUCCESS
    } else {
        eprintln!("abi-check: ABI divergence against host cc");
        ExitCode::FAILURE
    }
}

// ------------------------------------------------------------ midend-rate --

/// `xtask midend-rate` — the `c055bf8` X3 claw-back acceptance as a NAMED
/// PR-CI step, and the per-commit REPORT of the number itself.
///
/// The contract gates ≥80% of the overflow checks inside hot loops on
/// the checked-arith kernel tier (`corpus/kernels/`) being statically
/// eliminated — directly by the π-range analysis or by amendment 3's
/// loop-versioning backstop. The gate lives in `wolf_wir`'s
/// `midend_corpus` test (that is where the compiler crates are); this
/// lane runs exactly that test with output uncaptured and echoes the
/// measured rate, so the number is visible per commit instead of being
/// swallowed by the test harness on success.
fn midend_rate() -> ExitCode {
    let out = Command::new("cargo")
        .args([
            "test",
            "-p",
            "wolf_wir",
            "--test",
            "midend_corpus",
            "kernel_tier_elimination_rate",
            "--",
            "--nocapture",
        ])
        .output();
    let Ok(out) = out else {
        eprintln!("midend-rate: cannot run cargo");
        return ExitCode::FAILURE;
    };
    // The measurement prints on the test's stderr; echo the per-kernel
    // lines and the tier total verbatim — this IS the report.
    let text = String::from_utf8_lossy(&out.stderr);
    let mut reported = false;
    for line in text.lines() {
        if line.starts_with("kernel ") {
            eprintln!("midend-rate: {line}");
            reported |= line.starts_with("kernel tier elimination rate:");
        }
    }
    if !out.status.success() {
        eprintln!("midend-rate: the ≥80% elimination-rate acceptance FAILED");
        eprint!("{text}");
        return ExitCode::FAILURE;
    }
    if !reported {
        eprintln!("midend-rate: the test passed but printed no rate — the lane is stale");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

// -------------------------------------------------------------- debug-check --

/// `xtask debug-check` — the `8a5747d`/`0a68e8c` debuggability gate as a NAMED
/// PR-CI step (same rationale as `abi-check`): wolf's own DWARF in the
/// binary, the gdb transcript over the stepping fixture AND
/// `corpus/hello.lu`, and the issue-#26 mangling end-to-end. The tests
/// skip loudly where gdb or a native toolchain is absent — the linux
/// CI lane installs both, so a silent skip there is a lane bug, not a
/// green.
fn debug_check() -> ExitCode {
    let ok = run_ok(
        "cargo",
        &[
            "test",
            "-p",
            "wolf_driver",
            "--test",
            "debug_native",
            "--quiet",
        ],
    );
    if ok {
        eprintln!("debug-check: debug sections + debugger transcripts green");
        ExitCode::SUCCESS
    } else {
        eprintln!("debug-check: debuggability regression");
        ExitCode::FAILURE
    }
}

// ---------------------------------------------------------------- corpus --

/// Validate every corpus file's directive header. Phase *execution* is
/// stubbed until the compiler grows phases (`0a68e8c`); headers must parse and
/// use canonical phases today so the corpus stays a truthful ledger.
///
/// `--file=PATH` (repeatable) keeps only the named corpus files
/// (wolf-lang#1187: the relocated-target row needs a step that runs
/// something, not the whole corpus a second time). The gauntlet passes none.
fn corpus_cmd(args: &[String]) -> ExitCode {
    let mut wanted: Vec<PathBuf> = Vec::new();
    for a in args {
        match a.strip_prefix("--file=") {
            Some(p) => wanted.push(PathBuf::from(p)),
            None => {
                eprintln!("corpus: unknown argument `{a}`");
                eprintln!("usage: cargo xtask corpus [--file=PATH]...");
                return ExitCode::from(2);
            }
        }
    }
    let mut files = Vec::new();
    collect_wolf_files(Path::new("corpus"), &mut files);
    files.sort();
    let all = files.len();
    let files = match corpus::select_files(files, &wanted) {
        Ok(f) => f,
        Err(e) => {
            eprintln!("corpus: {e}");
            return ExitCode::FAILURE;
        }
    };
    if !wanted.is_empty() {
        eprintln!("corpus: --file selects {} of {all} file(s)", files.len());
    }
    let mut bad = 0u32;
    let mut parsed: Vec<(PathBuf, Directives)> = Vec::new();
    for f in &files {
        let src = match std::fs::read_to_string(f) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("corpus: {}: unreadable: {e}", f.display());
                bad += 1;
                continue;
            }
        };
        match corpus::parse_directives(&src) {
            Ok(d) => {
                if d.is_member() {
                    // compiled through its module's entry file
                    // (s12/D59: `member: true` or a plain file with no
                    // entry machinery at all)
                } else if d.phase.is_none() {
                    eprintln!("corpus: {}: missing `//! phase:` directive", f.display());
                    bad += 1;
                } else if d.check.is_none() {
                    eprintln!(
                        "corpus: {}: has `phase:` but no `check:` — an entry file carries \
                         both ([conf.directive.member])",
                        f.display()
                    );
                    bad += 1;
                } else {
                    parsed.push((f.clone(), d));
                }
            }
            Err(e) => {
                eprintln!("corpus: {}: {e}", f.display());
                bad += 1;
            }
        }
    }
    for (f, d) in &parsed {
        let phase = d.phase.as_deref().unwrap_or("?");
        eprintln!(
            "corpus: {} [phase: {phase}] {}",
            f.display(),
            if d.conforms.is_empty() {
                String::new()
            } else {
                format!("conforms: {}", d.conforms.join(", "))
            }
        );
    }
    // Phase execution + ledger enforcement (a founding rule):
    // the declared phase must equal the deepest phase that succeeds today.
    // Runs through the differential protocol so xtask stays independent of
    // compiler crates. A stub driver (verdict `unsupported`) skips checks.
    let mut executed = false;
    // wolf-lang#1187: how many files reached a phase engine. A step that
    // ran none passed once, so the count is printed and a zero fails.
    let mut ran = 0usize;
    // The two halves of the rejection ledger, counted from what the
    // compiler DID rather than from what the headers claim (`04daf40`).
    let mut rules = 0u32;
    let mut forward_pins = 0u32;
    // wolf-lang#1187: a driver that does not build, or cannot be found where
    // cargo put it, fails the step; it never leaves the corpus unexecuted.
    if !run_ok(
        "cargo",
        &["build", "-p", "wolf_driver", "-p", "wolf_rt", "--quiet"],
    ) {
        eprintln!("corpus: the driver did not build; no file was executed");
        return ExitCode::FAILURE;
    }
    let wolf = match xtask::wolf_bin::require("corpus") {
        Ok(w) => w,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::FAILURE;
        }
    };
    eprintln!("corpus: running {}", wolf.display());
    {
        for (f, d) in &parsed {
            // `phase: run` files execute NATIVELY (`0a68e8c`: compile, link,
            // run — the M1 gate). WOLF_NATIVE=1 keeps the argv shape
            // protocol-stable.
            let native = d.phase.as_deref() == Some("run");
            let out = match corpus::run_row(&wolf, f, native) {
                Ok(out) => out,
                Err(e) => {
                    eprintln!("corpus: {e}");
                    bad += 1;
                    continue;
                }
            };
            if !out.status.success() {
                eprintln!("corpus: {}: conform-run failed", f.display());
                eprintln!("  stderr: {}", String::from_utf8_lossy(&out.stderr).trim());
                bad += 1;
                continue;
            }
            let Ok(rec) = serde_json::from_slice::<serde_json::Value>(&out.stdout) else {
                eprintln!("corpus: {}: bad observation record", f.display());
                bad += 1;
                continue;
            };
            let verdict = rec["verdict"].as_str().unwrap_or("");
            let reached = rec["phase_reached"].as_str().unwrap_or("none");
            if verdict == "unsupported" && reached == "none" {
                continue; // stub driver: no phase engine at all
            }
            // `unsupported` with a real phase_reached still carries phase
            // evidence: everything through phase_reached completed clean.
            executed = true;
            ran += 1;
            // The forward-pin ledger (`04daf40`). A `check: fail(CODE)` file
            // is a claim that the compiler ENFORCES a rule. When the
            // compiler declines the file instead, the claim is an
            // intention, and it must say so — otherwise it is counted
            // as a rule by everything downstream, in the direction that
            // flatters us. Checked both ways so the marker cannot rot:
            // a pin that has since landed drops its `forward:` line in
            // the same commit that makes the rejection real.
            if matches!(d.check, Some(corpus::Check::Fail(_))) {
                if verdict == "unsupported" && d.forward.is_none() {
                    let why = String::from_utf8_lossy(&out.stderr)
                        .lines()
                        .find_map(|l| l.split_once("unsupported — ").map(|(_, w)| w.to_string()))
                        .unwrap_or_else(|| format!("declined at {reached}"));
                    eprintln!(
                        "corpus: {}: pins a rejection the compiler cannot make — it declines this \
                         file ({why}). That is an intention, not a rule: say so with \
                         `//! forward: <what is missing>`",
                        f.display(),
                    );
                    bad += 1;
                } else if verdict != "unsupported"
                    && let Some(reason) = &d.forward
                {
                    eprintln!(
                        "corpus: {}: `//! forward: {reason}` says this is not implemented, but the \
                         compiler answers `{verdict}` — the pin landed; drop the `forward:` line \
                         and let it count as a rule",
                        f.display(),
                    );
                    bad += 1;
                }
                if verdict.starts_with("fail(") {
                    rules += 1;
                } else if d.forward.is_some() {
                    forward_pins += 1;
                }
            } else if let Some(reason) = &d.forward
                && verdict != "unsupported"
            {
                eprintln!(
                    "corpus: {}: `//! forward: {reason}` says this is not implemented, but the \
                     compiler answers `{verdict}` — drop the stale marker",
                    f.display(),
                );
                bad += 1;
            }
            let reached_rank = corpus::phase_rank(reached).unwrap_or(0);
            // deepest phase that SUCCEEDS: reached on pass/run-verdicts,
            // one before reached on fail (reached = the phase that failed)
            let deepest_pass = if verdict.starts_with("fail(") {
                reached_rank.saturating_sub(1)
            } else {
                reached_rank
            };
            let declared = d.phase.as_deref().and_then(corpus::phase_rank).unwrap_or(0);
            if declared != deepest_pass {
                eprintln!(
                    "corpus: {}: header claims phase `{}` but deepest passing phase is `{}` — advance/retreat `//! phase:` deliberately",
                    f.display(),
                    d.phase.as_deref().unwrap_or("none"),
                    corpus::PHASES[deepest_pass],
                );
                bad += 1;
            }
            // The warning ledger (`5fb500e`): the record's `warnings` array
            // must carry exactly the codes the `warns:` directive
            // declares — the repo's own `--deny-warnings` posture (an
            // undeclared warning fails CI; a declared one that stops
            // firing is a stale header, equally loud).
            let mut fired: Vec<String> = rec["warnings"]
                .as_array()
                .map(|ws| {
                    ws.iter()
                        .filter_map(|w| w["code"].as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default();
            fired.sort();
            fired.dedup();
            if fired != d.warns {
                eprintln!(
                    "corpus: {}: warning ledger mismatch — fired [{}], header declares [{}] \
                     (declare with `//! warns:` or fix the warning; the corpus is \
                     --deny-warnings clean by decree)",
                    f.display(),
                    fired.join(", "),
                    d.warns.join(", "),
                );
                bad += 1;
            }
            // Expected-code matching: a `check: fail(CODE)` file whose
            // failure is observable today must fail with exactly that code.
            if let Some(corpus::Check::Fail(expected)) = &d.check
                && let Some(actual) = verdict
                    .strip_prefix("fail(")
                    .and_then(|v| v.strip_suffix(')'))
                && actual != expected
            {
                eprintln!(
                    "corpus: {}: expected fail({expected}) but got fail({actual})",
                    f.display()
                );
                bad += 1;
            }
            // `check: run(...)` assertion (`0a68e8c` — the M1 gate): a file
            // that reaches the run rung must exit/trap exactly as the
            // directive says, and its stdout must match with the
            // trailing newline ignored (`print` appends one;
            // [conf.directive.check]).
            // `exit=nonzero` is credited only to a program that was
            // BUILT (wolf-lang#399, wolf-lang#371): `wolf run` exits 1 on a
            // compile failure, which is exactly the class the weak claim
            // would otherwise score, so a `fail(..)` verdict under it is
            // red here by name, not only through the phase ledger below.
            // Scoped to `nonzero` on purpose: a `run(exit=trap(kind))`
            // fault witness may pin the DYNAMIC meaning of a rule this
            // compiler also refuses statically (faults/ carries two).
            if let Some(corpus::Check::Run(exp)) = &d.check
                && exp.exit == corpus::ExitExpect::Nonzero
                && verdict.starts_with("fail(")
            {
                eprintln!(
                    "corpus: {}: expects run(exit=nonzero) but the program does not compile \
                     ({verdict}) — a nonzero exit is never credited to a package that was not built",
                    f.display(),
                );
                bad += 1;
            }
            if let Some(corpus::Check::Run(exp)) = &d.check
                && (verdict.starts_with("exit(") || verdict.starts_with("trap("))
            {
                let exit_ok = exp.exit.matches(verdict);
                if !exit_ok {
                    eprintln!(
                        "corpus: {}: expected run({:?}) but the program's verdict is {verdict}",
                        f.display(),
                        exp.exit,
                    );
                    bad += 1;
                }
                if let Some(want) = &exp.stdout {
                    let got = rec["stdout_inline"].as_str().unwrap_or("");
                    let trimmed = got.strip_suffix('\n').unwrap_or(got);
                    if trimmed != want && got != want {
                        eprintln!(
                            "corpus: {}: expected stdout {want:?} but got {got:?}",
                            f.display()
                        );
                        bad += 1;
                    }
                }
            }
        }
    }
    eprintln!(
        "corpus: {} file(s), {} bad{}",
        files.len(),
        bad,
        if executed {
            " — phase ledger enforced via conform-run"
        } else {
            " — phase execution pending a non-stub driver"
        }
    );
    eprintln!("corpus: {ran} file(s) executed by {}", wolf.display());
    // wolf-lang#1187: no file reaching a phase engine is not a pass.
    if !executed && !parsed.is_empty() {
        eprintln!(
            "corpus: executed no file of {}: the step checked nothing (wolf-lang#1187)",
            parsed.len()
        );
        return ExitCode::FAILURE;
    }
    // Both numbers, never one corrected number (`04daf40`). A forward pin is
    // not a subtraction to be quietly applied to the rule count: it is
    // its own quantity, and a reader who is told only "N rules" cannot
    // tell whether the corpus grew a rule or grew an intention.
    if executed {
        eprintln!(
            "corpus: fail-pin ledger: {rules} rule(s) the compiler enforces, \
             {forward_pins} forward pin(s) it does not implement yet"
        );
    }
    if bad > 0 {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}

/// Every corpus file that is a `phase: run` ENTRY (not a `member:`
/// module) — the set that compiles end to end through both native tiers.
/// `8e6216b`'s IR-volume lane sweeps it because #70 states its budget "geomean
/// across the corpus", and the 13-kernel suite is a deliberately hot
/// sample of it.
fn corpus_run_entries() -> Vec<PathBuf> {
    let mut files = Vec::new();
    collect_wolf_files(Path::new("corpus"), &mut files);
    files.sort();
    files.retain(|f| {
        std::fs::read_to_string(f)
            .ok()
            .and_then(|src| corpus::parse_directives(&src).ok())
            .is_some_and(|d| !d.is_member() && d.phase.as_deref() == Some("run"))
    });
    files
}

/// `cargo xtask peel [FILTER] [--all]` — the survey lens over the
/// corpus (the c19 closeout's lesson made a tool): for every file the
/// lowering ledger marks `refused`, print what is BEHIND the fail-fast
/// reasons. A `behind:` line was collected by skipping the refusing
/// statement and lowering on, so it may be follow-on noise — the
/// contract is "the first reason per statement is reliable, the rest
/// are leads". Quiet for files where the survey adds nothing (--all
/// prints those too); FILTER substring-matches the path. Never a gate:
/// output is unsnapshotted, and `ci` does not run it.
fn peel_cmd(args: &[String]) -> ExitCode {
    let all = args.iter().any(|a| a == "--all");
    if let Some(bad) = args.iter().find(|a| a.starts_with("--") && *a != "--all") {
        eprintln!("peel: unknown flag `{bad}` (flags: --all)");
        return ExitCode::from(2);
    }
    let filter = args.iter().find(|a| !a.starts_with("--"));
    if !run_ok(
        "cargo",
        &["build", "-p", "wolf_driver", "-p", "wolf_rt", "--quiet"],
    ) {
        eprintln!("peel: driver build failed");
        return ExitCode::FAILURE;
    }
    let mut files = Vec::new();
    collect_wolf_files(Path::new("corpus"), &mut files);
    files.sort();
    let mut shown = 0u32;
    let mut behind_total = 0u32;
    let mut ices = 0u32;
    for f in &files {
        let rel = f.display().to_string();
        if let Some(pat) = filter
            && !rel.contains(pat.as_str())
        {
            continue;
        }
        let Ok(src) = std::fs::read_to_string(f) else {
            continue;
        };
        // Member files compile through their module's entry file (s12/D59).
        if corpus::parse_directives(&src).is_ok_and(|d| d.is_member()) {
            continue;
        }
        let mut cmd = Command::new(xtask::wolf_bin::wolf_exe());
        cmd.arg("conform-run")
            .arg(f)
            .arg("--json")
            .arg("--dump=peel");
        if let Some(root) = corpus::fixture_std_root(f) {
            cmd.arg("--std-root").arg(root);
        }
        let out = cmd.output();
        let Ok(out) = out else { continue };
        let stderr = String::from_utf8_lossy(&out.stderr);
        if !out.status.success() {
            // The lens must complete over the whole corpus; a panic
            // here is a survey bug, and hiding it would let the tool
            // rot exactly the way the ledger's masking did.
            eprintln!("peel: {rel}: ICE (exit {:?})", out.status.code());
            for l in stderr.lines().rev().take(3) {
                eprintln!("peel:   {l}");
            }
            ices += 1;
            continue;
        }
        let ledger: Vec<&str> = stderr
            .lines()
            .filter(|l| l.starts_with("peel: ledger: "))
            .collect();
        let behind: Vec<&str> = stderr
            .lines()
            .filter(|l| l.starts_with("peel: behind: "))
            .collect();
        behind_total += behind.len() as u32;
        if behind.is_empty() && !(all && !ledger.is_empty()) {
            continue;
        }
        shown += 1;
        eprintln!("peel: {rel}");
        for l in ledger.iter().chain(behind.iter()) {
            eprintln!("peel:   {}", l.trim_start_matches("peel: "));
        }
    }
    eprintln!(
        "peel: {shown} file(s) shown, {behind_total} reason(s) behind the ledger, {ices} ICE(s)"
    );
    if ices > 0 {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}

fn collect_wolf_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let p = entry.path();
        if p.is_dir() {
            collect_wolf_files(&p, out);
        } else if p.extension().is_some_and(|e| e == "lu") {
            out.push(p);
        }
    }
}

// --------------------------------------------------------- lane-coverage --

/// The lanes wolfgang can reach the `run` rung on, in report order.
/// `default` (no flag) is carried deliberately: its count is the
/// evidence that a plain `conform-run` compares nothing dynamically,
/// which is the shape of the bug lupin 0.1.9 was running into for four
/// pins before anyone noticed.
const RUN_LANES: &[(&str, &str)] = &[
    ("default", ""),
    ("checked", "--checked"),
    ("native", "--native"),
    ("release", "--release"),
];

/// The lanes the coverage figure is the union OF.
const COMPARED_LANES: &[&str] = &["checked", "native", "release"];

/// Coverage floors (`[proto.cmp.coverage]`, `f58da21` — wolf-lang#90).
///
/// Written in the shape of the release-parity floor
/// (`crates/wolf_driver/tests/release_native.rs`) and for the same
/// reason: a gate whose measured set can shrink in silence is a gate
/// that stays green while it stops testing anything. These RATCHET —
/// when a lane learns to execute more of the corpus, raise them in the
/// same commit; they are never lowered to make a run pass. Lowering one
/// is a deliberate, reviewed statement that the differential now sees
/// less than it did, and it needs the reason written next to it.
///
/// `f58da21` baseline, measured at that sprint's HEAD over 261 non-member
/// entries: checked 130, native 125, release 115, union 145, all-three
/// 110. The union is above the best single lane — that gap IS the
/// non-nesting wolf-lang#90 reported, and it is why no single-lane
/// count may stand in for the coverage of the differential.
///
/// Ratcheted once at the close of the `ba5dcf8`/wolf-lang#927/`17ba766` wave, over 271
/// entries, from integrated trunk rather than from any one lane: a
/// floor raised inside a branch breaks the next branch to merge for a
/// reason that is not its fault. The lanes are still not nested (union
/// 153, all three 118), which is the property the gate exists to keep
/// visible.
/// Ratcheted again by `5cb458c`, over 272 entries: the release lane goes
/// 123 → 134 in one step, because its last conc refusal (`func.addr`,
/// the compiled task entry) was the only thing keeping eleven
/// spawn-bearing programs off that lane. native +1 is `5cb458c`'s own new
/// corpus entry. `all-three` does NOT move: the CHECKED lane still
/// refuses structured concurrency by name (C1, deferred), so the two
/// native lanes and the checked lane remain un-nested — which is
/// exactly the fact this gate exists to keep visible.
/// Ratcheted by `5d0d3ac`, over 273 entries: every number moves by exactly
/// one, and `all-three` moves for the first time since it was set. One
/// file did it — `memory/byte_view_escape.lu` was `fail(E1015)`, a
/// refusal every lane agreed on, and is now a run every lane agrees on
/// (the lend degrades to a copy and warns W1004). A file that was
/// refused everywhere and now runs everywhere is the one shape that
/// raises the intersection, so +1 on `all-three` is not a floor
/// getting looser; it is a rule the compiler stopped enforcing because
/// the program had a meaning all along.
/// Ratcheted by `525c250`, over 275 entries: every number moves by exactly
/// two, and all two are NEW files — `generics/first_of_list.lu` (the
/// #105 program) and `generics/two_instances.lu`, the first corpus
/// entries that call a generic free function with concrete arguments
/// and run. They run on every lane, so `all-three` moves with them; a
/// POPULATION change, not a lane learning something. No pre-existing
/// file moved lanes: the five that refused for monomorphization lost
/// that reason and kept their real next one (four are c06 — dispatch
/// tables, a fn value as an argument — and `comptime/norm_linear.lu`
/// is `2c6980a`'s unelaborated generic nominal), so native/release did not
/// gain a single old file. The `525c250` contract expected `rows/hof_tail`
/// to be the +1; it is not, and the ledger says why.
/// Ratcheted by `626231a`, over 275 entries: native and release +1, union
/// +1, checked and `all-three` unchanged. One pre-existing file moved
/// — `conc/proc_spawn_loop.lu`, refused since `5cb458c` as "a proc spawned
/// in a loop (its env outlives every extent here — `626231a`)", now runs on
/// both native tiers because the runtime copies a proc's argument
/// record before the spawn returns (`[abi.native.procenv]`). The
/// checked lane still refuses structured concurrency by name (C1,
/// deferred), so `all-three` does not move: the last "concurrency"
/// refusal on the native lanes is gone, and the lanes stay un-nested
/// for the reason this gate exists to show.
/// Ratcheted by `635ef63` over 279 entries: native/release +8 — eight files
/// whose only native blocker was static trait dispatch (the c06
/// deferral) now run; checked +0 — the checked rung still refuses
/// impl-bearing modules by name (#12), which is why `all-three` moves
/// only +2 (derive-shaped movers with no impl in the entry surface).
/// The `635ef63` contract guessed all-three would not move; two files
/// measured otherwise, and the union (+6) is the honest sum: the two
/// lanes that gained overlap the checked lane on two entries only.
/// (History: `2c6980a` 145/142/142 — the four `corpus/generics/` witnesses,
/// +4 every lane.)
/// Ratcheted by `18931bc` over 279 entries: native and release +2, union
/// +2 — `rows/hof_tail.lu` and `rows/inferred_private.lu`, refused
/// since always because WIR had no opcode to call through a fn value
/// (#112), run on both native tiers through `call.ind`. checked +0:
/// the checked rung still refuses the module-item read that produces
/// the value (#12), so `all-three` holds at 127 — the first ratchet
/// whose all-three prediction MEASURED true, stated for the record.
/// Ratcheted by `4727bfb` over 279 entries: native and release +1 —
/// `traits/dyn_ok.lu` runs, its dispatch lowered to the existing ops
/// (pair split, slot load, `18931bc`'s `call.ind`; zero new opcodes).
/// checked +0 and union +0: the checked lane was ALREADY executing
/// the file (its refusal only ever lived in WIR), which is exactly
/// why `all-three` moves +1 — the native tiers joining a file the
/// checked lane held is the one shape where all-three moves without
/// union moving. Nothing constructs a dyn value yet (the filed
/// surface decision), so this is the dispatch chain compiling and
/// linking, with its execution pinned by the backends' hand-built
/// vtable fixture.
/// Adjusted by `de9b737` over 280 entries — the one DELIBERATE lowering in
/// this table's history, with the reason the gate demands: checked
/// 145 → 144 and all-three 128 → 127, because `traits/dyn_ok.lu` now
/// CONSTRUCTS and CALLS through its pairs (`[mem.dyn.unsize]`),
/// and the checked rung refuses "trait dispatch in checked execution"
/// by name — a pre-existing posture (#12's family) that never bit
/// while the `4727bfb` dispatch chain was dead code behind the missing
/// construction rule. The file did not regress; it gained the content
/// the checked executor never supported, and pretending otherwise
/// would need the pin softened. native holds 153; release holds 153
/// (the vtable's slot shims are call-graph edges and DFE roots now —
/// without that the release tier refused a table whose shims the
/// partitioner had separated or eliminated). union holds 170. The
/// new `traits/dyn_temp_refused.lu` is `rejected` (E0810 fail-pin,
/// lupin divergence recorded as wolf-interp#31) and sits outside
/// every run count.
/// Ratcheted by #12 over 280 entries: the checked executor learned
/// the dispatch family, and the `de9b737` retreat's restoration
/// (144 → 145 predicted) MEASURED at 144 → **153** — nine files, not
/// one, because the retreat's file was only the youngest member of
/// the family the executor refused. Trait dispatch reads the
/// record (impl override, then trait default with `Self` carried
/// per-frame); qualified calls key the record's own method name (the
/// dotted callee was the miss); fn VALUES land (`Value::Fn`, the
/// `635ef63`/`18931bc` twin — hof_tail and inferred_private execute); `dyn`
/// dispatch reads the concrete type the cast stamped on the
/// value; generic bodies bind their rigids at the call site from the
/// caller's typed args (the machine's monomorphization). all-three
/// 127 → **136** — every mover already ran on both native tiers.
/// union holds 170: the checked lane joined files others held, the
/// mirror of `4727bfb`'s move. One divergence found and FIXED en route:
/// the trait-impl index was overwriting the inherent one, so
/// `d.speak()` answered the trait — ty.method.order's witness
/// (`method_inherent.lu`) now prints `woof` then `spoken 7`,
/// byte-identical to lupin.
/// Ratcheted by the front-end lane (#111/#116/#23/#119, 2026-08-21):
/// five witnesses enter at run — explicit generic application
/// (`generics/explicit_apply`, plus `grammar/brackets_generic_call`
/// waking from its resolve pin), a qualified module fn as a value
/// (`typecheck/fn_value_import`), a payload-free variant as a bare
/// value across a module boundary (`typecheck/variant_value`), and an
/// impl on a primitive (`traits/prim_impl`). Native/release take all
/// five (+5); the checked executor reaches three of them (+3);
/// all-three follows the checked lane (+3). Counts measured by this
/// gate, not predicted.
// `62da7cf` ratchet over 288 entries: `kernels/guarded_stencil.lu` (the
// overlap-guard witness) executes on native and release — 159 → 160
// each, union 176 → 177. checked holds 156 and all-three holds 139:
// like the other `kernels/` perf witnesses, it is outside the checked
// executor's run set, so the lanes' non-nesting is unchanged.
// `7b5897b` ratchet over 290 entries: net crosses (c26, #118). The two `dae8ea0`
// witnesses (`net/echo_roundtrip`, `net/refused_row`) plus the new
// `net/read_deadline` timeout witness execute on native and release
// for the first time, and `net/spawn_accept` (the blocking-honesty
// witness) joins them — 160 → 164 each. checked gains the timeout
// witness (156 → 157; spawn_accept stays outside its run set: C1
// defers structured concurrency there). union 177 → 179, all-three
// 139 → 142 (the three non-conc net files now run everywhere).
// `fc7fdec` ratchet over 292 entries — the region VALUE tier (c25): four
// new witnesses. `memory/region_value_pass.lu` and
// `memory/region_value_return.lu` execute on all three lanes (native
// and release learned the handle-as-value lowering; the checked
// executor always ran regions) — +2 native, +2 release, +2 all-three.
// `memory/region_value_container.lu` and `memory/region_value_elem.lu`
// pin the refusals that REMAIN (a region behind an aggregate boundary
// / a container element) and execute on the checked lane only — with
// the two movers, checked +4 and union +4. Counts measured by this
// gate, not predicted.
// `fc7fdec` ratchet #2 over 299 entries — the closure value tier (c25):
// native and release +3 each (165), union +3 (184). One PRE-EXISTING
// file moved — `memory/prov_holy_grail.lu`, refused since `8f49989` as
// "closure lowering outside `spawn`", runs on both native tiers now
// that a capture-free closure lambda-lifts to a `635ef63` fn value — plus
// the two new run witnesses (`closure_value_paths`,
// `closure_kill_list`). checked holds 160 and all-three holds 141:
// the checked executor still refuses closures by name ("closures in
// checked execution", the #12 family), so the native tiers pulled
// ahead — the non-nesting this gate exists to keep visible. The four
// new refusal witnesses (escape/write/mut/region-capture) execute on
// no lane and sit outside every run count.
// merge ratchet (`7b5897b` + `fc7fdec`, over 301 entries): the two lanes ratcheted
// off the same base over DISJOINT movers (net/* vs memory/*), so the
// merged floors are the sum of both deltas — measured by this gate on
// the merged tree, not predicted.
// `3f4a007` ratchet over 301 entries: json and process cross (c26's last
// arms, #118). `json/query.lu`, `json/rows.lu`, `os/spawn_rows.lu`
// execute on native and release for the first time — 169 → 172 each,
// all-three 144 → 147 (the checked lane always ran all three; the
// native tiers joined files it held, the `4727bfb` mirror shape). checked
// holds 161 and union holds 186 — no file entered or left the union,
// which is exactly what a crossing of checked-held files looks like.
// The last two `checked lane only` arms are gone from the lowering;
// the checked-native builtin split is CLOSED. Counts measured by this
// gate, not predicted.
// `7187c6d` ratchet over 302 entries: the raw-literal decode fix (#76).
// `strings/raw_fences.lu` — the `#`-fenced forms the off-by-one never
// met — executes on all three lanes: +1 everywhere (162/173/173,
// union 187, all-three 148). `lints/raw_interp_braces.lu` advanced
// `phase: wir` → `run` in the same commit but moves no count: every
// lane already EXECUTED it (with the opening quote in the value); the
// stale pin only stopped the harness from judging its output. Counts
// measured by this gate, not predicted.
// `7187c6d` ratchet #2 over 304 entries: the entry-signature rule (#106).
// `typecheck/main_unit_row.lu` — the run witness holding E0414's
// legal boundary (`fn main() -> !()`) — executes on all three lanes:
// +1 everywhere (163/174/174, union 188, all-three 149). Its fail
// twin `typecheck/main_returns_str.lu` executes on no lane (a static
// rejection, the residue class the divergence used to hide from) and
// moves no count. Counts measured by this gate, not predicted.
// `7187c6d` ratchet #3 over 306 entries: call-divergence in fallback
// position (#35, narrowed). `rows/handler_diverge_call.lu` — the
// generic handler whose tail is the literal `assert(false)`, hit path
// — executes on all three lanes (+1 each, +1 all-three). Its trap
// twin `rows/handler_diverge_trap.lu` executes on native and release
// (the miss path traps `assert` there) while the checked executor
// refuses the raising call in argument position by name — the `fc7fdec`
// non-nesting shape: native/release +2 to 176, checked +1 to 164,
// union +2 to 190, all-three +1 to 150. Counts measured by this gate,
// not predicted.
// `7187c6d` ratchet #4 over 310 entries: the callable tier's two gaps
// (#116). One PRE-EXISTING file moved — `typecheck/fn_value_import`,
// whose qualified cross-module fn value the checked executor refused
// while both compiled tiers ran it, now runs on all three lanes:
// checked +1 to 165, all-three +1 to 151. The new
// `typecheck/nested_fn_value.lu` — a nested named fn as a fn value —
// executes on native and release (+1 each to 177, union +1 to 191);
// the checked executor still refuses the closure family by name, the
// `fc7fdec` split. Its capture twin `nested_fn_capture.lu` executes on no
// lane. Counts measured by this gate, not predicted.
// `7187c6d` ratchet #5 over 311 entries: #29's probe-close witness.
// `resolve/leaf_twins` — two same-leaf modules (`fmt.float`,
// `math.float`) coexisting, cross-importing, and disambiguated with
// `use … as` — executes on all three lanes: +1 everywhere
// (166/178/178, union 192, all-three 152). The issue's collapse no
// longer reproduces anywhere; this file keeps it that way. Counts
// measured by this gate, not predicted.
// `87405ac` ratchet over 317 entries: the rulings land. Six new
// run-phase witnesses. The first ruling's three — `rows/nested_row_return` and
// `nested_row_param` advancing resolve→run plus the new
// `nested_row_merge_payload` — execute on all three lanes (+3 each,
// +3 all-three). The second's three: `tag_let_position` and
// `tag_shadow_local` execute on all three (+2 each, +2 all-three;
// the checked lane's WRONG let value is #122, but coverage counts
// execution reach); `tag_arg_position` executes on native and release
// only (the checked executor refuses the raising call in argument
// position by name — the `fc7fdec` non-nesting shape): native/release +1.
// Totals 171/184/184, union 198, all-three 157. Counts measured by
// this gate, not predicted.
// `d27b5c9` ratchet over 319 entries: the header-promotion witnesses.
// `kernels/hot_header` (the b3 push-loop shape, promotion gated in
// midend_corpus.rs) and `kernels/hot_header_alias` (the aliasing
// complement, refusal gated) execute on native and release (+2 each
// to 186, union +2 to 200); the checked executor reports both
// unsupported ("this operator in checked execution" — the
// guarded_stencil verdict, same tier, same shape), so checked and
// all-three hold at 171/157. Counts measured by this gate, not
// predicted.
// `21b129e` ratchet over 323 entries: the crypto probe pays back (c27,
// wave five). Four new run-phase witnesses, each executing on ALL
// three lanes, so every number moves by exactly four:
// `kernels/sha256_block` (#130 — the checked tier's new wrapping
// shift/bitwise arms carry a full FIPS 180-4 compression),
// `typecheck/wrap_narrow_cast` (#131 — itrunc to wrapping targets),
// `generics/list_wrapping_elem` (#132 — the SHA-512 K-table shape),
// and `memory/mut_param_field_lend` (#133 — mut field paths off mut
// parameters re-lend into the caller's slot). No pre-existing file
// moved lanes: the checked tier's non-wrapping bitwise refusal holds
// (`hot_header`/`guarded_stencil`/`walk_twice` keep their honest
// verdicts), and #122's fix changes tag_let_position's checked
// VERDICT (exit 1 -> exit 0), not its execution reach. Totals
// 175/190/190, union 204, all-three 161. Counts measured by this
// gate, not predicted.
// `da8582d` ratchet over 333 entries: the constant-time tier lands (c28).
// Three new run-phase witnesses, each a #[consttime] fn executing on
// ALL three lanes (the verifier gates the shared ladder pre-fork and
// costs nothing off-attribute), so every number moves by exactly
// three: `kernels/ct_tag_compare` (the accumulate-then-single-check
// tag shape, scalar limbs), `kernels/ct_cswap` (the arithmetic
// conditional-select), and `ct/public_len` (the public(…) exemption
// driving a loop bound). The seven ct refusal witnesses land as
// static rejections (E1601-E1607, `rejected` class) and by design do
// not move coverage. No pre-existing file moved lanes — the
// off-by-default proof at the coverage level. Totals 178/193/193,
// union 207, all-three 164. Counts measured by this gate, not
// predicted.
// `77466a3` ratchet over 346 entries: the numeric-literal system (the
// anchor) lands with the c2f witness and its litmus battery, and #138's
// int↔float casts close. Nine new run-phase witnesses execute on the
// lanes: six adopt/propagate/divide litmus files plus the c2f witness
// all run on ALL three lanes (checked/native/release each +9), and the
// three cast run-witnesses (`cast_int_to_float`, and the two
// float→int trap faults `cast_float_overflow_trap`/`cast_float_nan_trap`)
// reach native/release but not checked (native/release each +1 more).
// The static-refusal litmus files (numlit_value_refused,
// numlit_float_to_int_refused, numlit_ambiguity_named) land as
// `rejected` and by design do not move coverage. No pre-existing file
// moved lanes — Group A's zero-churn proof at the coverage level.
// Totals 187/203/203, union 217, all-three 173. Counts measured by this
// gate, not predicted.
//
// `d99d81a` ratchet over 348 entries: signal RECEPTION lands (c30, #126). Two
// new run-phase witnesses. `signal_loopback.lu` — the deterministic
// sequential loopback (listen→raise→wait) — runs on ALL three lanes:
// the checked machine models signals as a pure in-machine queue, the
// native/release lanes deliver the real SIGHUP through the reactor's
// task layer (checked/native/release each +1, all-three +1, union +1).
// `signal_supervisor.lu` — the wws shape, a parked supervisor woken by
// a sibling's raise — reaches native/release but the checked lane
// refuses it BY NAME (`spawn` is structured concurrency, C1-deferred),
// so native/release each +1 more (union +1). No pre-existing file moved
// lanes. Totals 188/205/205, union 219, all-three 174. Counts measured
// by this gate, not predicted.
//
// `64a38f3` ratchet over 353 entries: c27's fifth small-debts pass. Five new
// run-phase witnesses, each three-lane, so every lane and both
// intersections move +5. `net/byte_roundtrip.lu` — the #137 binary
// round-trip (0xFF + embedded NUL + a split codepoint) over loopback,
// byte-equal on all three lanes. `faults/wrap_top_bit_as_int.lu` and
// `faults/wrap_high_as_i32.lu` — the #135 out-of-range wrapping→int
// TRAP at both widths, `typecheck/wrap_as_int_in_range.lu` — its
// in-range converting twin. `rows/iter_diverging_else_bound.lu` — the
// #139 witness: a List bound through a diverging `else` iterates, and
// the reject path propagates (the checked-tier `return <row>` fix). No
// pre-existing file moved lanes (full corpus 0-bad). Totals
// 193/210/210, union 224, all-three 179. Counts measured by this gate.
//
// `90c90df` ratchet over 356 entries: c27's sixth small-debts pass. Three
// new run-phase witnesses, each three-lane, so every count moves +3.
// `generics/list_imported_elem/` — the #140 program:
// `List[geo.Point]()` with an IMPORTED element type, constructed,
// pushed, and read back across the module boundary (the refusal never
// lived in monomorphization — sema's bracket-arg type reading only
// knew a bare ident, so the `mod.Type` member shape fell through to
// the generic-data refusal). `generics/list_struct_elem.lu` — its
// LOCAL twin, the regression pin: it ran before the fix and the
// per-file sweep shows it verdict-stable. `net/line_reader_bytes.lu`
// — #46's buffered fill riding `64a38f3`'s byte path: a read boundary
// inside `é`, buffered as bytes, decoded at the protocol layer (zero
// compiler change; `64a38f3` made it free). The full per-file three-lane
// sweep shows exactly ONE pre-existing file moving: the #140 witness
// itself, refused@resolve → run on all three. Totals 196/213/213,
// union 227, all-three 182. Counts measured by this gate, not
// predicted.
//
// `dde12aa` ratchet over 358 entries: the shim travels with its spawner
// (#136, c31's first clustering-correctness sprint). Two new
// run-phase witnesses, both native+release only (the checked machine
// refuses spawn AND closures by name — C1-deferred / borrow-only
// closures, the `d99d81a` precedent): `conc/spawn_cluster_split.lu` — the
// wolf-wws parked-forwarder shape reduced, a spawner whose program
// partitions into two clusters; at base the release tier refused
// `func.addr of @main.task0.entry outside this object's subset`
// while native ran it, and the v3 summary's `refs=` edge (a
// `func.addr` reference is reachability the call graph cannot see)
// fuses the shim into its spawner's cluster cap-exempt.
// `memory/closure_cluster_split.lu` — the same class one constructor
// over (`fc7fdec`): `@main.cls0` split from `main` refused identically at
// base, covered by the same edge by construction, never by a spawn
// special case. Native/release each +2, union +2; checked and
// all-three unchanged — the deltas are exactly the two new files, no
// pre-existing file moved lanes. Totals 196/215/215, union 229,
// all-three 182. Counts measured by this gate, not predicted.
//
// `54857aa` ratchet over 362 entries: the OS random source lands (c30's
// second rung, #143). Three new run-phase witnesses, each THREE-lane —
// every lane makes the real platform call (the checked machine is a
// host process; `[os.random.checked]`), so every count moves +3:
// `os/random_differs.lu` — two 32-byte draws differ (the weakest
// honest property a witness can pin without becoming a statistical
// instrument; the draws compare to each other, never to a pinned
// byte). `os/random_edges.lu` — length 0 is the empty list, 64 KiB
// comes back complete and in-range (the fill loop owns the short-read
// boundary). `os/random_negative_trap.lu` — n < 0 is trap(assert) on
// every lane ([os.random.fill]; the OS-failure trap of
// [os.random.trap] rides the same nonzero-rc branch). The comptime
// refusal witness (`comptime/sandbox_os_random.lu`, E0701) lands as
// `rejected` and by design does not move coverage. No pre-existing
// file moved lanes — the deltas are exactly the three new files.
// Totals 199/218/218, union 232, all-three 185. Counts measured by
// this gate, not predicted.
// `53f6191` ratchet over 362 entries: the loop and the layout (c32's first
// codegen-debts pass, #142/#144 — both found by real TLS code). Four
// new run-phase witnesses, each three-lane, so every count moves +4.
// `memory/carried_quotient_pair.lu` / `carried_quotient_nested.lu` —
// the #142 shapes (a floordiv quotient carried across sequential and
// nested index-write loops, TweetNaCl `modL`): at base the release
// mid-end ICEd on them (versioning against a stale CFG missed the
// second loop's loop-closed live-out routing; the verifier's
// edge-located token rule is the other half).
// `memory/list_session_struct.lu` / `list_mixed_width_struct.lu` —
// the #144 shapes (a `bool`/`i32` beside wider fields in a `List`
// element): at base the native tier refused the non-tiling packed
// stride; the stride now rounds up to the element's alignment. The
// full per-file three-lane sweep diff is exactly the four new files —
// no pre-existing file moved lanes. Totals 200/219/219, union 233,
// all-three 186. Counts measured by this gate, not predicted.
// merge ratchet (`54857aa` + `53f6191`, over 366 entries): the two lanes
// ratcheted off the same base over DISJOINT movers — `54857aa`'s three
// os/random witnesses and `53f6191`'s four codegen witnesses, all
// three-lane — so the merged floors are the sum of both deltas
// (+3 and +4 on every count). Measured by this gate on the merged
// tree, not predicted.
// A ratchet over 368 entries: the boundary primitive completes
// (c33-strings' first sprint, #17). Two new run-phase witnesses, each
// three-lane, so every count moves +2. `strings/chars_walk.lu` —
// `chars()` yields the Unicode scalars and the width walk
// reconstructs byte offsets that land on exactly the boundaries `get`
// accepts ([mem.str.chars]; lupin 0.1.13 refuses `chars()` by name,
// so the file is wolfc-lane evidence). `strings/boundary_battery.lu`
// — the 2-byte/3-byte/4-byte battery (é/中/🐺): lead vs continuation
// bytes through the byte view, whole-char `get` hits, and every
// mid-code-point slice a `{none}` refusal — this one runs under lupin
// too and agrees. No pre-existing file moved lanes. Totals
// 205/224/224, union 238, all-three 191. Counts measured by this
// gate, not predicted.
// `a900b8c` ratchet over 374 entries: the scalar gets a type (c33-strings'
// second sprint). Six new run-phase witnesses, each three-lane,
// so every count moves +6; the migrated `strings/chars_walk.lu`
// (`chars()` now yields `List[char]`) stays three-lane, so it moves
// nothing. `strings/char_battery.lu` — literals at all four UTF-8
// widths, escape spellings, both casts, and the domain's legal edges
// (0, 0xD7FF, 0xE000, 0x10FFFF). `strings/char_order.lu` — scalar
// order and equality plus match-over-char dispatch.
// `strings/char_interp.lu` — `{c}` prints the character (stdout
// pinned; a spec takes the str surface). `faults/char_cast_
// surrogate_trap.lu` / `_range_trap.lu` / `_negative_trap.lu` — the
// three `int as char` refusals by name, trap(overflow) on every lane
// (the surrogate gap is the critical one for strings). No pre-existing file
// moved lanes — the deltas are exactly the six new files. Totals
// 211/230/230, union 244, all-three 197. Counts measured by this
// gate, not predicted.
// `30824b7` ratchet over 377 entries: the compiler does not panic (#151).
// Three new run-phase witnesses, every one a shape that CRASHED the
// compiler before this sprint. `strings/match_str_const_scrutinee.lu`
// — `match` over str literals with an interned-literal scrutinee, the
// build-time-decided candidates (the Braun `use_var` panic and its
// unreachable-block siblings). `typecheck/match_guard_const.lu` — the
// guard that decides at build time; the checked executor still
// refuses match guards by name ("this expression shape in checked
// execution"), so checked moves +2 while native/release move +3.
// `typecheck/match_chain_reuse.lu` — a chain-block constant
// re-mentioned after the match (the [dominance] GVN-leak neighbour);
// three-lane. Totals 213/233/233, union 247, all-three 199. Counts
// measured by this gate, not predicted.
// `30824b7` second ratchet over 383 entries: E0415 and the #152 pinning.
// Five more run-phase witnesses. `typecheck/numlit_extremes.lu` — the
// legal signed extremes, i64::MIN through the direct `-<literal>`
// spelling every tier now decodes in one step; three-lane.
// `typecheck/numlit_u64_edge.lu` — `u64::MAX` runs on the native
// tiers; the checked executor's i64 value model refuses the spelling
// by name, so checked moves +4 while native/release move +5.
// `typecheck/numlit_list_element_width.lu` and the two
// `faults/overflow_list_pop_*` twins — the #152 program pinned
// correct beside the traps at both widths; all three-lane
// (trap(overflow) counts as an executing verdict). Totals
// 217/238/238, union 252, all-three 203. Counts measured by this
// gate, not predicted.
// `de9593b` ratchet over 380 entries: the module explains itself.
// Four new run-phase witnesses, each three-lane, so every count moves
// +4. `resolve/bare_sibling/pair.lu` — a directiveless sibling is a
// member and its fn is in scope (#149 probe 1). `resolve/plain_subdir/
// main.lu` — a subdirectory module with no `member: true` resolves
// (#145 both ways; the marked spelling is `resolve/two_mod/`).
// `resolve/standalone_pair/left.lu`/`right.lu` — two standalone mains
// coexist in one directory (`member: false` and the entry pair). The
// two fail-phase witnesses (`dup_bare`, `broken_sibling`) join the
// rejection ledger instead. Totals 215/234/234, union 248, all-three
// 201. Counts measured by this gate, not predicted.
// merge (`30824b7` + `de9593b`, 2026-08-28): disjoint witness sets (eight
// crash/literal witnesses; four module-formation witnesses), so the
// deltas compound. Counts measured by this gate on the merged tree,
// not predicted.
// wolf-lang#428 measurement, linux/x86-64 (the 16-cpu Linux host), over 634 entries — the c06
// residue's place model and three product-pattern refusals. BEFORE, on
// this branch's base: checked 362, native 400, release 399, union 417,
// all-three 345. AFTER: checked 364, native 405, release 404, union
// 419, all-three 350. The deltas decompose exactly, which is the point
// of reading them: FOUR new entries (`memory/mut_arg_element` and
// `memory/mut_place_nested` run on all three lanes; `memory/
// mut_elem_excl` and `memory/mut_elem_nested_call` are static
// rejections and by design move no lane count, which is why `rejected`
// goes 199 -> 201), and THREE pre-existing files that MOVED LANES —
// `grammar/match_arm_deep_tree`, `grammar/match_arm_str_in_product`
// and `grammar/match_arm_or_inside_product`, each of which the checked
// lane already ran and the native pipe refused BY NAME. So checked
// moves +2 (the two new run witnesses only), native and release move
// +5 (two new, three movers), all-three moves +5, and the union moves
// only +2 because the three movers were already in it through checked.
// The "other lanes reach and it does not" column reads the same fact
// from the other side: native 17 -> 14 and release 18 -> 15, exactly
// the three movers; checked stays at 55. Counts measured by this gate
// on this host, not predicted.
//
// The linux floors below are NOT raised by this lane, and that is a
// deliberate refusal with a reason. They sit at 221/242/242/256/207
// against a measurement of 364/405/404/419/350 — **143 entries of
// slack on the union**, which is the wolf-lang#306 defect (a gate a lane could
// lose coverage under and stay green) on the linux line rather than
// the macOS one. Raising it here would set a floor four entries above
// what any SIBLING wave-45 branch can measure, since those branches do
// not carry this lane's corpus files, and break every one of them on
// merge — the hazard this file's own note about branch-local floor
// raises describes. The re-measure belongs to whoever closes the wave,
// on the merged tree, in one commit. Recorded here so the hole is a
// written number rather than an absence.
// Floors are PER-PLATFORM and MEASURED, never inherited (`7a77edd`): the
// linux numbers are linux measurements and stay untouched; each newly
// ported host ratchets from its own first measurement.
#[cfg(not(any(target_os = "macos", target_os = "windows")))]
const LANE_FLOORS: &[(&str, usize)] = &[("checked", 221), ("native", 242), ("release", 242)];
#[cfg(not(any(target_os = "macos", target_os = "windows")))]
const UNION_FLOOR: usize = 256;
#[cfg(not(any(target_os = "macos", target_os = "windows")))]
const ALL_THREE_FLOOR: usize = 207;
// windows/x86-64 — its OWN line, never the macOS or linux numbers:
// measured on the windows-latest runner (the probe workflow prints the
// count; the floor is set to what it printed and ratchets from there).
// wolf-lang#207 opened the clif gate at 259/255/0/274/0 with 21 rows refused by
// construct name (the task layer, procs, channels/select, sync/when,
// os.signal, net deadlines — `wolf_rt` compiled for windows without
// its task layer, reactor, and signal delivery). wolf-lang#218 crossed all
// three, retired the by-name table, and re-measured at 306d0fc
// (probe run 33614917814) over 449 entries: checked 261 (parity with
// macOS/linux — the lane never touched the host); native 278 (parity
// with macOS: every row the task layer, the reactor, and the signal
// surface reach there reaches here); release 0 (DARK by design — the
// LLVM tier refuses windows by name until its windows release tier, and `lane_coverage_cmd`
// expects the darkness: a dark lane with a nonzero floor is the loud
// host-cannot-measure SKIP instead); union 295; all-three 0 (no
// release lane to intersect). Counts measured by this gate on that
// runner, not predicted.
// wolf-lang#229 ratchet, windows' own line, read off PR #229's windows job
// (run 33699979461, head 608ae1d) over 457 entries: checked 266,
// native 284, release 0 (DARK by design), union 301,
// all-three 0 — the two live lanes at exact macOS parity again
// (266/284 there too). The four wolf-lang#229 run-phase witnesses reach both
// lanes on this host (the byte pipe is the same WIR on every backend;
// the #224 witness pins the row, not the kernel's delivery — Windows
// discards the reply buffered before an RST close, which is why the
// row reads to the `closed` row rather than counting bytes). Counts
// measured by this gate on that runner, not predicted.
// wolf-lang#236 ratchet, windows' own line, read off PR #236's windows job
// (run 33724011699, head c08cec6) over 469 entries: checked 272,
// native 290, release 0 (DARK by design), union 307,
// all-three 0. Six new run-phase witnesses reach both live lanes on
// this host — the four byte-producer rows (`memory/byte_producers_ledger`,
// `memory/consumed_walk_charges_nothing`, `strings/bytes_roundtrip`,
// `net/echo_bytes`), `grammar/bom_at_start` (a BOM-prefixed file
// runs) and `net/unix_echo`, which on this host answers the
// `unsupported` row BY NAME and prints the same relations (the
// witness's construction: one stdout on every host; the AF_UNIX
// kernel probe beside it passed on the same run — the serving rung
// is `docs/platforms.md`'s named gap, not this floor's). Counts
// measured by this gate on that runner, not predicted.
#[cfg(target_os = "windows")]
const LANE_FLOORS: &[(&str, usize)] = &[("checked", 272), ("native", 290), ("release", 0)];
#[cfg(target_os = "windows")]
const UNION_FLOOR: usize = 307;
#[cfg(target_os = "windows")]
const ALL_THREE_FLOOR: usize = 0;
// `7a77edd`, measured on macOS/aarch64 the day the gate lifted: checked and
// native at FULL linux parity (221/242, union 256 — the port left no
// coverage behind), release honestly 0 (the `c650e73` tier refused this
// host by name until its own c13 sprint).
// `63454f6`, measured the day the RELEASE gate lifted: release 242 and
// all-three 207 — full linux parity; the release tier executes every
// corpus entry here that it executes there. Counts measured by this
// gate on this host, not predicted and not inherited.
// `c1ca543` ratchet over 397 entries, RE-MEASURED on macOS/aarch64 on the
// tree that carries `63454f6`'s release tier (the branch's own measurement
// predated it; a rebase re-measures, never inherits): the index
// chooses its origin. Six new run-phase witnesses.
// `grammar/index_origin_file.lu` — the file-wide marker, every
// `[gram.expr.index.origin]` table row, stdout pinned; three-lane.
// `grammar/index_origin_scopes.lu` — the statement form, nested
// restore, innermost-wins, interpolation; three-lane.
// `grammar/index_origin_closure.lu` — the lexical-scope closure
// witness; the checked executor still refuses capturing closures by
// name, so checked moves +5 while native/release move +6.
// `faults/index_origin_zero.lu` — `xs[0]` under `index(1)` traps
// bounds BY THE SHIFT; three-lane. `faults/index_origin_min_
// overflow.lu` — the checked shift's int.min corner traps overflow;
// three-lane. `lints/index_origin_get.lu` — `.get` is origin-free,
// W0317 pinned; three-lane. The two fail-phase witnesses
// (`index_origin_misplaced` E0211, `index_origin_bad` E0813) join
// the rejection ledger (115 → 117). No pre-existing file moved
// lanes. Totals 226/248/248, union 262, all-three 212. Counts
// measured by this gate, not predicted.
// s128 ratchet over 401 entries: comma-grouped binders. One new
// run-phase witness — `grammar/let_group.lu`, the comma group with a
// later binder reading an earlier one — runs on every lane, so every
// count moves +1 (a POPULATION change; no pre-existing file moved
// lanes). The two refusal teach-notes (`let_group_one_init`,
// `let_group_bare_tuple`) join the rejection ledger, and
// `let_group_destructure` waits at `mem` for #173's landing. Totals
// 227/249/249, union 263, all-three 213. Counts measured by this
// gate, not predicted.
// s128 item 2 ratchet over 404 entries: destructuring bindings land
// (#173). Two new run witnesses (`memory/destructure_bind.lu`,
// `memory/destructure_partial_live.lu`) run three-lane, and
// `grammar/let_group_destructure.lu` — parked at `mem` by item 1 —
// now runs on every lane too, so every count moves +3 (one parked
// file moved lanes, two are population). The partial-move fault twin
// (`destructure_partial_move`, E1001) joins the rejection ledger.
// Totals 230/252/252, union 266, all-three 216. Counts measured by
// this gate, not predicted.
// A ratchet over 408 entries: #172 lands — `+`/`+=`
// on two strs is interpolation-append. One new run witness
// (`strings/concat_plus.lu`: the legal chain, `+=` in every spelling
// the program needs) runs three-lane, so every count moves +1; the
// three mix pins (`concat_mix_int`/`concat_mix_char`/`concat_int_str`,
// E0409) join the rejection ledger. Totals 231/253/253, union 267,
// all-three 217. Counts measured by this gate, not predicted.
// s128 item 4 ratchet over 412 entries: List slicing lands (#171,
// `[mem.list.slice]`). Four new run-phase witnesses, each three-lane
// — `memory/list_slice.lu` (open/`^n`/closed forms + `for` over a
// slice value), `memory/list_slice_edges.lu` (the empty edges and
// double-`^n`), and the two `faults/` bounds twins (oob, reversed —
// traps are runs) — so every count moves +4. Totals 235/257/257,
// union 271, all-three 221. Counts measured by this gate, not
// predicted.
// wolf-lang#186 ratchet over 416 entries: the #184 witnesses — a probe
// trio (`strings/byte_view_slice_lent.lu`,
// `memory/list_slice_owned_call.lu`, `memory/list_slice_inline_owned.lu`)
// and the `faults/` reversed twin through the lend — are four NEW
// files every lane executes (the lent shape compiles natively for the
// first time; traps are runs), so every count moves +4: a population
// change, no pre-existing file moved lanes. Totals 239/261/261,
// union 275, all-three 225. Counts measured by this gate, not
// predicted.
// wolf-lang#186 item 2 ratchet over 422 entries: struct patterns land (#179,
// `[gram.pat.struct]`). Two new run-phase witnesses, each three-lane
// — `memory/struct_pattern_binder.lu` (the whole binder surface) and
// `memory/struct_destructure_partial_live.lu` (field-granular
// partial moves) — so every count moves +2; the four other wolf-lang#186
// witnesses are static pins (E1001/E0403/E0814) and the match-arm
// deferral (`refused@mem` on every lane, deliberately). Totals
// 241/263/263, union 277, all-three 227. Counts measured by this
// gate, not predicted.
// wolf-lang#194 ratchet over 430 entries: the product match domain lands in
// arms (#179, c06 retired for tuples AND structs in one commit).
// native/release +5 each — four new three-lane run witnesses
// (`grammar/tuple_pattern_match_arm`, `match_arm_product_nested`,
// `match_arm_at_binding`, `typecheck/match_arm_product_unreachable`)
// plus the wolf-lang#186 deferral pin `grammar/struct_pattern_match_arm`
// FLIPPING from refused@mem to run on every lane (the "must advance
// loudly" payoff). checked +10: the same five, two checked-only new
// entries (`match_arm_deep_tree`, `match_arm_str_in_product` — the
// c06 residue the native pipe still refuses by name, which the
// value-wise matcher walks), and THREE pre-existing files the
// executor newly runs — `rows/qmark_defer` and
// `typecheck/match_guard_const` (the arm guard evaluated its wrapper
// node instead of its condition, an early lesson relearned) and
// `typecheck/match_exhaustive` (payload patterns now match
// value-wise; a qualified ctor's dotted tag compares spelling-blind,
// the way native compares tag IDS). union 277 → 284 (+7); all-three
// 227 → 235 (+5 new, +3 the movers native already ran — the checked
// lane joining files others held, `4727bfb`'s mirror). Counts measured by
// this gate, not predicted.
// A ratchet over 431 entries: the scope-exit `defer` witness. ONE new
// run-phase file — `grammar/defer_loop_turn` — and it executes on all
// three lanes, so every count moves by exactly one
// (252/269/269, union 285, all-three 236). No pre-existing file moved
// lanes: the release carries a spec amendment and two diagnostics
// fixes, none of which changes what any lane will run. Counts measured
// by this gate, not predicted.
// r04, #189's pin over 432 entries: `grammar/char_uni_seven_digits` is
// a static rejection (E0101, the seven-digit `\u{…}`) and by design
// moves no count — the floors below are that change's, re-measured on this
// tree and unchanged. #190 landed NO witness: `Point { x .. }` is an
// accept-set divergence (wolfgang runs it, lupin 0.1.20 refuses E0201),
// so nothing here may pin either side until it is ruled.
// r04 ratchet #2 over 434 entries: the #192 diagnostics pair. Two new
// run-phase witnesses, each three-lane and each byte-identical to lupin
// 0.1.20, so every count moves by exactly two (254/271/271, union 287,
// all-three 238): `lints/region_call_allocates` (the W1001
// counter-example — no `warns:` header, so the corpus itself asserts
// the warning stays silent) and `memory/region_unit_tail_call` (the
// E1010 counter-example, both error edges in tail position). No
// pre-existing file moved lanes: both fixes make the compiler accept
// and stay quiet where it was wrong, and neither touches a refusal any
// lane was carrying. Counts measured by this gate, not predicted.
// wolf-lang#202 ratchet over 436 entries: #187's query half. Two new run-phase
// witnesses — `memory/region_bytes_query` and
// `memory/region_bytes_value` (the region accounting builtins:
// relations pinned, units per-tier by design) — and each executes on
// all three lanes, so every count moves by exactly two
// (256/273/273, union 289, all-three 240). No pre-existing file moved
// lanes: the builtins are new surface; nothing they touch changes an
// existing verdict. Counts measured by this gate, not predicted.
// wolf-lang#202 ratchet #2 over 441 entries: the #196 or-pattern pins plus
// The three static rejections. `grammar/match_arm_or_inside_product`
// executes on the CHECKED lane only (native refuses by name — the
// join-params c06 residue), so checked and the union move by exactly
// one (257, union 290); `grammar/match_arm_or_over_product` runs on NO
// wolfc lane (checked refuses it too — the refused@mem residue grows
// by one, which is the pin's point: lupin runs it, and the differ now
// carries the divergence in the ledger instead of nowhere). The three
// E0201 separator witnesses are static rejections and by design move
// no count. Counts measured by this gate, not predicted.
// wolf-lang#204 ratchet over 444 entries: #187's cap half. Three new
// run-phase witnesses — `faults/region_cap_breach` and
// `memory/region_cap_boundary` execute on all three lanes (the budget
// derives from a measured `region_bytes` reading, so each tier
// breaches or lands at-cap in its own ledger units), while
// `conc/proc_cap_fault_join` (the contained-trap join read) executes
// on the two native lanes only (the checked lane still refuses
// structured concurrency by name, C1). So checked and all-three move
// by exactly two (259/242) and native/release/union by exactly three
// (276/276/293). No pre-existing file moved lanes: the cap is new
// surface, and containment changes no root-domain verdict. Counts
// measured by this gate, not predicted.
// wolf-lang#229 ratchet over 457 entries: the byte arrives and two paths
// straighten. Measured on this tree BEFORE the sprint's rows at
// 262/280/280, union 297, all-three 245 (trunk 5241ab7 sat above its
// last pinned line; the pin is re-measured here, never inherited).
// Four new run-phase witnesses execute on all three lanes —
// `typecheck/byte_casts` (truncation/widening at 0/255/256/-1, every
// operator widening to int, octet order), `typecheck/byte_shapes`
// (struct field, List[byte], match binding, `{b}`/`{b:x}`),
// `memory/byte_list_ledger` (the #203 mirror: relations, never units)
// and `net/peer_close_after_serve` (#224: a deadline armed on a
// reset socket) — so every count moves by exactly four
// (266/284/284, union 301, all-three 249). `typecheck/byte_narrow_fail`
// is a static rejection (E0401 + the teach-note) and by design moves
// no count. No pre-existing file moved lanes: `byte` was a name every
// lane refused by construct before, so nothing it touches changes an
// existing verdict, and the #224 fix only widens what `net_deadline`
// accepts. Counts measured by this gate, not predicted.
// wolf-lang#236 ratchet over 469 entries: the producers speak bytes (#231),
// the phantom 16x (#232), unix-domain sockets (#227) and the layout codes'
// string-layout codes (#230). Measured on this tree at the sprint's
// head: six new run-phase witnesses execute on all three lanes —
// `memory/byte_producers_ledger` (F-0104's after-table as relations),
// `memory/consumed_walk_charges_nothing` (#232's relation),
// `strings/bytes_roundtrip`, `net/echo_bytes` (an echo over
// List[byte]), `net/unix_echo` (served on this host; refused by name
// on windows, same stdout by construction) and `grammar/bom_at_start`
// (a BOM-prefixed file runs) — so every count moves by exactly six
// (272/290/290, union 307, all-three 255). The five layout-code refusal
// witnesses and `typecheck/byte_elem_arith_fail` are static
// rejections and by design move no count. The 11 pre-existing
// byte-view files moved TYPES, not lanes: each still executes where
// it did (the blast radius inside this corpus, spelled `as int` /
// `List[byte]`). Counts measured by this gate, not predicted.
// wolf-lang#240 ratchet over 471 entries: the listener a prefork server needs
// (#234/#235). Two new run-phase witnesses. `net/reuse_port` executes
// on all three lanes — the checked machine serves `net_listen_with`
// through a hand mirror of the runtime's bind — so every count moves
// by one for it; `net/inherit_listener` executes on the two native
// lanes only, because the checked machine refuses an inherit set BY
// NAME with the construct named (it is the `wolf` binary interpreting
// a program, so the child would be the compiler's), which is the
// refused@mem residue growing by one rather than a hole. So checked
// and all-three move by exactly one (273/256) and native/release/union
// by exactly two (292/292/309). No pre-existing file moved lanes: both
// builtins are new surface, and the two fixes this sprint carries (a
// test pipe's CLOEXEC, `zext` from `bool`) change no lane's verdict on
// any existing file. Counts measured by this gate, not predicted.
// wolf-lang#240 ratchet #2 over 472 entries: the reactor's readiness surface
// (#127). ONE new run-phase witness — `net/wait_readiness` — and it
// executes on all three lanes, because `[os.net.wait]` is the one
// clause this sprint carries that names no host: every tier-1 kernel
// answers the readiness question (`poll(2)`, `WSAPoll`) and the
// checked machine mirrors the runtime call for call. So every count
// moves by exactly one (274/293/293, union 310, all-three 257). No
// pre-existing file moved lanes. Counts measured by this gate, not
// predicted.
// wolf-lang#240 ratchet #3 over 473 entries: `os_cpus` (#233). ONE new
// run-phase witness — `os/cpus` — on all three lanes (`[os.cpus]`
// names no host either; every tier reads the same source), so every
// count moves by exactly one (275/294/294, union 311, all-three 258).
// No pre-existing file moved lanes. Counts measured by this gate, not
// predicted.
// wolf-lang#244 ratchet over 474 entries: the accept race (#242,
// `[os.net.accept]`). ONE new run-phase witness — `net/accept_race`
// — and it executes on the two native lanes only, like
// `net/inherit_listener` before it: the race needs two processes on
// one inherited listener, and the checked machine refuses an inherit
// set BY NAME (the refused@mem residue grows by one, not a hole). So
// native/release/union move by exactly one (295/295/312) and
// checked/all-three hold (275/258). No pre-existing file moved lanes:
// the fix changes what a lost race DOES, not any verdict — every
// listener the corpus binds is single-owner and never loses one.
// Counts measured by this gate, not predicted.
// wolf-lang#262 ratchet over 477 entries: the syscall goes first (#257,
// `[os.net.io]`) and the gathered write with `TCP_NODELAY` (#254,
// `[os.net.writev]`, `[os.net.nodelay]`). THREE new run-phase
// witnesses — `net/syscall_first`, `net/writev_gather`, `net/nodelay`
// — and every one executes on all three lanes: none of the three
// clauses names a host, and the checked machine serves the gather and
// the option through the same std calls the runtime uses. So every
// count moves by exactly three (278/298/298, union 315, all-three
// 261). No pre-existing file moved lanes: the posture change moves a
// cost, not a verdict — every row the corpus reads off a socket is the
// row it read before. Counts measured by this gate, not predicted.
// wolf-lang#269 ratchet over 483 entries: the first chapter compiles (#263,
// `str.to_int`) and the stat on a handle (#261, `[os.fs.fstat]`).
// THREE new run-phase witnesses — `strings/to_int` (the parse battery,
// byte-identical to lupin — 0.1.27 when wolf-lang#269 measured it, and
// 0.1.28 once r12 moved the magnitude rows in),
// `rows/to_int_not_an_int` (the row
// out of `main`) and `fs/fstat` (the handle stat's relations) — and
// every one executes on all three lanes, so every count moves by
// exactly three (281/301/301, union 318, all-three 264). No
// pre-existing file moved lanes: `errors.lu` and
// `grammar/else_default.lu` already used `to_int` at resolve and stay
// where their other constructs hold them. Counts measured by this
// gate, not predicted.
// wolf-lang#306 ratchet, macOS/aarch64, RE-MEASURED over 502 entries — and the
// re-measurement is the point of this entry. The floors had not moved
// since wolf-lang#269 (281/301/301, union 318, all-three 264) while six
// sprints of witnesses landed on top of them, so the gate had eight
// entries of slack: a lane could have LOST coverage and stayed green.
// The measurement on this branch is checked 291, native 318, release
// 318, union 335, all-three 274, and the floors are set to it. Two of
// those entries are wolf-lang#306's own — `fs/open_nonblock` (`[os.fs.open]`'s
// mode 5) and `net/accept_posture` (what a program observes of the
// accept posture and the nodelay deferral: nothing) — and both
// execute on all three lanes, because neither clause names a host and
// the checked machine opens the same file and serves the same option
// through the same std calls the runtime uses. No pre-existing file
// moved lanes: both clauses move a COST, and every row the corpus
// reads off a socket or a handle is the row it read before. Counts
// measured by this gate on this host, not predicted and not
// inherited.
#[cfg(target_os = "macos")]
const LANE_FLOORS: &[(&str, usize)] = &[("checked", 291), ("native", 318), ("release", 318)];
#[cfg(target_os = "macos")]
const UNION_FLOOR: usize = 335;
#[cfg(target_os = "macos")]
const ALL_THREE_FLOOR: usize = 274;

/// One lane's observation of one corpus entry.
struct LaneObs {
    verdict: String,
    phase: String,
    /// The lane's own words for a refusal, lifted off stderr. Derived
    /// every run from the compiler that produced it, so the residue's
    /// reasons cannot drift out of date the way a hand-kept list would.
    reason: Option<String>,
}

/// Why one lane observation did not produce a record.
enum LaneStop {
    /// Exit 2: the environment cannot drive this lane (no cc/clang,
    /// no libwolf_rt.a) — the caller skips LOUDLY rather than
    /// reporting a lane that never ran as a lane that covers nothing.
    Environment(String),
    /// Any other failure — a crash or a malformed record is a
    /// regression, never a skip. The exit-code asymmetry is the
    /// point (`7a77edd`): exit 2 alone means "could not run"; everything
    /// else means "ran and broke", and a ported host must never be
    /// silently green through the wrong branch.
    Broken(String),
    /// wolf-lang#430: the entry never returned. A regression like `Broken`, but
    /// the sweep CONTINUES past it and reports every hung entry at the
    /// end — one name is a symptom, the list is the diagnosis, and a
    /// port bring-up cannot afford one CI cycle per hanging program.
    Hung(String),
}

/// Run `conform-run` on one file in one lane.
/// How long one `conform-run` observation may take before the entry is
/// declared hung (wolf-lang#430). Entries run in well under a second; the
/// margin is for a cold runner compiling natively, not for a program
/// that blocks. The point is that the number exists at all: without
/// one, a single hanging entry takes the job's whole budget and the
/// log names nothing.
const LANE_OBSERVE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

/// Run `cmd` to completion, or `Ok(None)` if it outlives `limit` (the
/// child is killed and reaped). `std::process` has no waitable
/// timeout, so the output is drained on a thread and the wait is the
/// join.
fn run_with_deadline(
    mut cmd: Command,
    limit: std::time::Duration,
) -> std::io::Result<Option<std::process::Output>> {
    cmd.stdin(std::process::Stdio::null());
    cmd.stdout(std::process::Stdio::piped());
    cmd.stderr(std::process::Stdio::piped());
    let mut child = cmd.spawn()?;
    // The pipes are drained by threads, never by the waiter: a chatty
    // child that fills a pipe buffer blocks, and that would look
    // exactly like the hang this function exists to catch.
    let mut out = child.stdout.take().expect("piped");
    let mut err = child.stderr.take().expect("piped");
    let oh = std::thread::spawn(move || {
        let mut b = Vec::new();
        let _ = std::io::Read::read_to_end(&mut out, &mut b);
        b
    });
    let eh = std::thread::spawn(move || {
        let mut b = Vec::new();
        let _ = std::io::Read::read_to_end(&mut err, &mut b);
        b
    });
    let deadline = std::time::Instant::now() + limit;
    let status = loop {
        match child.try_wait()? {
            Some(st) => break st,
            None => {
                if std::time::Instant::now() >= deadline {
                    // Kill and REAP: an abandoned child would keep the
                    // pipes open, the drain threads parked, and on
                    // windows the job itself alive.
                    let _ = child.kill();
                    let _ = child.wait();
                    return Ok(None);
                }
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
        }
    };
    Ok(Some(std::process::Output {
        status,
        stdout: oh.join().unwrap_or_default(),
        stderr: eh.join().unwrap_or_default(),
    }))
}

fn lane_observe(wolf: &Path, file: &Path, flag: &str) -> Result<LaneObs, LaneStop> {
    let mut cmd = Command::new(wolf);
    cmd.arg("conform-run").arg(file).arg("--json");
    if let Some(root) = corpus::fixture_std_root(file) {
        cmd.arg("--std-root").arg(root);
    }
    if !flag.is_empty() {
        cmd.arg(flag);
    }
    let out = run_with_deadline(cmd, LANE_OBSERVE_TIMEOUT)
        .map_err(|e| LaneStop::Broken(format!("spawn wolf: {e}")))?
        .ok_or_else(|| {
            // wolf-lang#430: a corpus entry that never returns used to consume
            // the whole job's timeout and be CANCELLED — no verdict, no
            // file name, nothing in the log but a gap. One hanging
            // program is a regression like any other and must read as
            // one, so it is named here and the run goes red. It is its
            // OWN stop class, not `Broken`, because the sweep keeps
            // going: stopping at the first hang reports one file when
            // the answer a port needs is all of them.
            LaneStop::Hung(format!(
                "conform-run {flag} HUNG on {} — no verdict after {}s",
                file.display(),
                LANE_OBSERVE_TIMEOUT.as_secs()
            ))
        })?;
    if out.status.code() == Some(2) {
        return Err(LaneStop::Environment(format!(
            "environment cannot drive `{flag}`: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    if !out.status.success() {
        return Err(LaneStop::Broken(format!(
            "conform-run {flag} failed on {}: {}",
            file.display(),
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    let rec: serde_json::Value = serde_json::from_slice(&out.stdout)
        .map_err(|e| LaneStop::Broken(format!("bad record: {e}")))?;
    let stderr = String::from_utf8_lossy(&out.stderr);
    let reason = stderr
        .lines()
        .find_map(|l| l.split_once("unsupported — "))
        .map(|(_, why)| why.split_whitespace().collect::<Vec<_>>().join(" "));
    Ok(LaneObs {
        verdict: rec["verdict"].as_str().unwrap_or("").to_string(),
        phase: rec["phase_reached"].as_str().unwrap_or("none").to_string(),
        reason,
    })
}

/// Why no lane executed an entry — the residue, classified. The classes
/// are computed from the records on every run, never declared in a list
/// somebody has to remember to update: that is the whole reason the
/// number cannot rot into folklore between differentials.
///
/// `forward` is the one class a header participates in (`04daf40`): a file
/// whose `check:` pins a rejection the compiler cannot make yet is
/// refused, not rejected, and its own header says which construct is
/// missing. The declaration cannot rot either — `xtask corpus` fails if
/// the marker outlives the refusal it describes — and without it the
/// entry sits in `refused@…` beside genuine scope gaps while every
/// count downstream reads its `fail(…)` pin as an enforced rule.
fn residue_class(obs: &BTreeMap<&str, LaneObs>, forward: bool) -> String {
    let lanes: Vec<&LaneObs> = COMPARED_LANES.iter().filter_map(|l| obs.get(l)).collect();
    if forward && lanes.iter().all(|o| o.verdict == "unsupported") {
        return "forward".to_string();
    }
    if lanes.iter().all(|o| o.verdict.starts_with("fail(")) {
        // Rejected by every lane: a NEGATIVE entry. It IS compared — at
        // its rejection rung, under [proto.cmp.rung] — so it is not a
        // hole in the differential, only outside the run rung. Counting
        // these as a coverage failure would be the same error in the
        // other direction: treating a working comparison as a gap.
        "rejected".to_string()
    } else if lanes.iter().all(|o| o.verdict == "unsupported") {
        // Declined by every lane: the real scope gap, and the number
        // this sprint exists to drive down. The rung it stopped at is
        // the coarse machine-readable reason, and it is always present
        // even where the lane printed no prose (the typecheck rung
        // declines silently today — the per-lane `reason` is null there
        // and the rung is what carries the meaning).
        let deepest = lanes
            .iter()
            .map(|o| o.phase.as_str())
            .max_by_key(|p| corpus::phase_rank(p).unwrap_or(0))
            .unwrap_or("none");
        format!("refused@{deepest}")
    } else {
        // Lanes disagreeing about whether the program is even admissible
        // — one rejects it, another declines it. Never silent.
        "mixed".to_string()
    }
}

/// The ratchet comparison, behind a function on purpose: a platform
/// whose floor is 0 (a tier not yet measured there — windows' release lane)
/// is a legitimate state, and clippy's `absurd_extreme_comparisons`
/// would otherwise deny the literal `n < 0` on that host alone.
fn below_floor(n: usize, floor: usize) -> bool {
    n < floor
}

/// `cargo xtask lane-coverage [--json]` — publish what the differential
/// actually covers (`[proto.cmp.coverage]`; wolf-lang#90).
///
/// lupin 0.1.11 measured this from OUTSIDE the runner, on the grounds
/// that auditing a lane with itself is circular, and found the three
/// run-reaching lanes are not nested: 56 of the entries it executes are
/// met by no wolfgang lane at all. This command is that audit brought
/// in-tree and made a gate — same measurement, same definition of
/// "executed" (`protocol::covered_at_run`), run on every commit so the
/// figure cannot decay into folklore between differentials.
fn lane_coverage_cmd(args: &[String]) -> ExitCode {
    let json = args.iter().any(|a| a == "--json");
    // `--rows`: every observation as one line — file, lane, verdict,
    // and the lane's own refusal words — the per-row table a port
    // bring-up reads off a CI log (wolf-lang#207's windows probe).
    let rows = args.iter().any(|a| a == "--rows");
    if !run_ok(
        "cargo",
        &["build", "-p", "wolf_driver", "-p", "wolf_rt", "--quiet"],
    ) {
        eprintln!("lane-coverage: failed to build wolf + the runtime staticlib");
        return ExitCode::FAILURE;
    }
    let wolf = xtask::wolf_bin::wolf_exe();
    let mut files = Vec::new();
    collect_wolf_files(Path::new("corpus"), &mut files);
    files.sort();
    // Members compile through their module's entry file, so they
    // are not entries and must not sit in the denominator. The same
    // pass collects the forward pins (`04daf40`) — entries whose `check:`
    // records an intention rather than a rule the compiler enforces.
    let mut forward: BTreeSet<String> = BTreeSet::new();
    files.retain(|f| {
        let Some(d) = std::fs::read_to_string(f)
            .ok()
            .and_then(|s| corpus::parse_directives(&s).ok())
        else {
            return true;
        };
        if d.forward.is_some() {
            forward.insert(f.display().to_string());
        }
        !d.is_member()
    });

    let mut cov = xtask::protocol::Coverage::default();
    let mut per_file: BTreeMap<String, BTreeMap<&str, LaneObs>> = BTreeMap::new();
    // Lanes this host cannot drive at all (exit 2 on their first
    // observation). A lane whose floor on this host is 0 is EXPECTED
    // dark (the platform's own floor line says the tier is not here
    // yet — windows' release lane until it is lit): it is recorded dark and
    // the other lanes keep measuring, so the port's coverage is a
    // number, not a skip. A dark lane with a nonzero floor is a host
    // that cannot measure what it is supposed to (no `cc`, no clang):
    // the loud SKIP, never a silent green — and never a floor failure
    // blamed on a lane that could not run.
    let mut dark: BTreeSet<&str> = BTreeSet::new();
    // wolf-lang#427's invariant ([proto.record.pass]). The default lane's clean
    // stop is `pass`; `wir`/`unsupported` is the spelling that said
    // "a construct in this program is outside my scope" about every
    // clean program in the corpus, and nothing may bring it back. It
    // is checked here and not in a unit test because the corpus is the
    // only place the claim is worth anything: a unit test asserts one
    // program, this asserts every one we have.
    let mut clean_called_unsupported: Vec<String> = Vec::new();
    // wolf-lang#430: every entry that never returned, collected rather than
    // fatal-on-first (see [`LaneStop::Hung`]).
    let mut hung: Vec<String> = Vec::new();
    for f in &files {
        let key = f.display().to_string();
        for (lane, flag) in RUN_LANES {
            if dark.contains(lane) {
                continue;
            }
            match lane_observe(&wolf, f, flag) {
                Ok(obs) => {
                    if rows {
                        eprintln!(
                            "lane-coverage: row {lane:<8} {:<22} {key}{}",
                            obs.verdict,
                            obs.reason
                                .as_deref()
                                .map(|r| format!(" — {r}"))
                                .unwrap_or_default()
                        );
                    }
                    let rec = serde_json::json!({
                        "phase_reached": obs.phase, "verdict": obs.verdict,
                    });
                    cov.observe(lane, &key, &rec);
                    if *lane == "default" && obs.phase == "wir" && obs.verdict == "unsupported" {
                        clean_called_unsupported.push(key.clone());
                    }
                    per_file.entry(key.clone()).or_default().insert(lane, obs);
                }
                Err(LaneStop::Environment(e)) => {
                    let floor = LANE_FLOORS
                        .iter()
                        .find(|(l, _)| l == lane)
                        .map_or(0, |(_, n)| *n);
                    if floor == 0 {
                        eprintln!("lane-coverage: lane `{lane}` is DARK on this host — {e}");
                        dark.insert(lane);
                        continue;
                    }
                    // Loud skip, never a silent green: a lane that could
                    // not run is not a lane that covers nothing.
                    eprintln!("lane-coverage: SKIP — {e}");
                    return ExitCode::SUCCESS;
                }
                Err(LaneStop::Broken(e)) => {
                    // A lane that RAN and broke is a regression, not a
                    // skip (the `7a77edd` exit-code asymmetry).
                    eprintln!("lane-coverage: {e}");
                    return ExitCode::FAILURE;
                }
                Err(LaneStop::Hung(e)) => {
                    eprintln!("lane-coverage: {e}");
                    hung.push(e);
                }
            }
        }
    }

    let union = cov.union(COMPARED_LANES);
    let all_three = cov.intersection(COMPARED_LANES);
    let uncovered = cov.uncovered(COMPARED_LANES);
    eprintln!(
        "lane-coverage: {} non-member corpus entries ([proto.cmp.coverage])",
        cov.entries()
    );
    for (lane, _) in RUN_LANES {
        let n = cov.lane(lane);
        let holes = cov.holes(lane, COMPARED_LANES).len();
        eprintln!(
            "lane-coverage:   {lane:<8} executes {n:>3} at run{}{}",
            if COMPARED_LANES.contains(lane) {
                format!("  ({holes} the other lanes reach and it does not)")
            } else {
                String::new()
            },
            if dark.contains(lane) {
                "  [DARK on this host]"
            } else {
                ""
            }
        );
    }
    eprintln!(
        "lane-coverage:   UNION {} of {} — all three {}, so the lanes are {}nested",
        union.len(),
        cov.entries(),
        all_three.len(),
        if union.len() == all_three.len() {
            ""
        } else {
            "NOT "
        }
    );

    // The residue, by class. `rejected` entries are compared at their
    // rejection rung and are NOT counted as a coverage failure; the
    // `refused` ones are the honest gap; `forward` entries pin a
    // rejection that does not exist yet and are neither.
    let mut by_class: BTreeMap<String, Vec<&String>> = BTreeMap::new();
    for f in &uncovered {
        let Some(obs) = per_file.get(f) else { continue };
        by_class
            .entry(residue_class(obs, forward.contains(f.as_str())))
            .or_default()
            .push(f);
    }
    for (class, fs) in &by_class {
        eprintln!("lane-coverage:   residue `{class}`: {}", fs.len());
        if class == "forward" {
            // Named, not just counted: the whole point of the class is
            // that a reader can see which file is an intention.
            for f in fs {
                eprintln!("lane-coverage:     forward pin: {f}");
            }
        }
    }
    // Both numbers, never one corrected number. `rejected` is what
    // every compared lane really refuses to compile — the rules; a
    // forward pin looks identical from outside the compiler (a
    // `fail(CODE)` header no lane executes) and is not one, so folding
    // the two together miscounts in the direction that flatters us.
    eprintln!(
        "lane-coverage:   static rejections: {} rule(s) every lane enforces, {} forward pin(s) \
         no lane can make yet",
        by_class.get("rejected").map_or(0, Vec::len),
        by_class.get("forward").map_or(0, Vec::len),
    );
    if json {
        for f in &uncovered {
            let Some(obs) = per_file.get(f) else { continue };
            let lanes: serde_json::Map<String, serde_json::Value> = COMPARED_LANES
                .iter()
                .filter_map(|l| {
                    obs.get(l).map(|o| {
                        (
                            (*l).to_string(),
                            serde_json::json!({
                                "verdict": o.verdict,
                                "phase_reached": o.phase,
                                "reason": o.reason,
                            }),
                        )
                    })
                })
                .collect();
            println!(
                "{}",
                serde_json::json!({
                    "file": f,
                    "class": residue_class(obs, forward.contains(f.as_str())),
                    "forward": forward.contains(f.as_str()),
                    "lanes": lanes,
                })
            );
        }
    }

    // The ratchet. Coverage may rise and may not fall.
    let mut fell = false;
    if !hung.is_empty() {
        eprintln!(
            "lane-coverage: {} entry/lane observation(s) NEVER RETURNED — a corpus program \
             that does not terminate is a regression, and the list is the diagnosis (find \
             the blocking op each one never leaves: a `join`, a `recv`, a `when`):",
            hung.len()
        );
        for h in &hung {
            eprintln!("lane-coverage:   {h}");
        }
        fell = true;
    }
    if !clean_called_unsupported.is_empty() {
        eprintln!(
            "lane-coverage: {} default-lane record(s) spell a CLEAN LOWERING `unsupported` at \
             `wir` — [proto.record.pass] says `pass`; `unsupported` is a claim about the \
             PROGRAM and there is nothing wrong with these:",
            clean_called_unsupported.len()
        );
        for f in &clean_called_unsupported {
            eprintln!("lane-coverage:   {f}");
        }
        fell = true;
    }
    for (lane, floor) in LANE_FLOORS {
        let n = cov.lane(lane);
        if below_floor(n, *floor) {
            eprintln!(
                "lane-coverage: the `{lane}` lane executes {n} entries, below its floor of {floor} \
                 — a lane stopped running programs it used to run; fix the refusal or lower the \
                 floor deliberately, with the reason"
            );
            fell = true;
        }
    }
    if below_floor(union.len(), UNION_FLOOR) {
        eprintln!(
            "lane-coverage: union coverage {} is below the floor of {UNION_FLOOR} — the \
             differential sees less of the corpus than it did",
            union.len()
        );
        fell = true;
    }
    let all_three_holds = !below_floor(all_three.len(), ALL_THREE_FLOOR);
    if !all_three_holds {
        eprintln!(
            "lane-coverage: all-three coverage {} is below the floor of {ALL_THREE_FLOOR} — the \
             lanes are diverging in scope, not converging",
            all_three.len()
        );
        fell = true;
    }
    if fell {
        return ExitCode::FAILURE;
    }
    eprintln!(
        "lane-coverage: floors held (checked/native/release/union/all-three \
         ≥ {}/{}/{}/{UNION_FLOOR}/{ALL_THREE_FLOOR})",
        LANE_FLOORS[0].1, LANE_FLOORS[1].1, LANE_FLOORS[2].1,
    );
    ExitCode::SUCCESS
}

// ----------------------------------------------------------------- bench --

/// Reference kernels: name -> self-timed ops per invocation. Values sized
/// for ~100ms per run. The wolf slot activates at M1 (s31/s44).
const KERNELS: &[(&str, u64)] = &[
    ("alias_daxpy", 20_000),
    ("list_alloc", 400),
    ("aos_dot", 1_500),
    ("word_count", 60),
];

fn bench_cmd(args: &[String]) -> ExitCode {
    if args.first().map(String::as_str) == Some("diff") {
        return bench_diff(&args[1..]);
    }
    if args.first().map(String::as_str) == Some("ritual") {
        return ritual::ritual(&args[1..]);
    }
    if args.first().map(String::as_str) == Some("gate") {
        let Some(path) = args.get(1) else {
            eprintln!("bench gate: need <t1.jsonl>");
            return ExitCode::from(2);
        };
        return bench_t1::gate(path);
    }
    let mut track = None;
    let mut runs: u32 = 10;
    let mut out_path: Option<PathBuf> = None;
    let mut kernels: Option<String> = None;
    for a in args {
        if let Some(v) = a.strip_prefix("--track=") {
            track = Some(v.to_string());
        } else if let Some(v) = a.strip_prefix("--runs=") {
            runs = v.parse().expect("--runs=N");
        } else if let Some(v) = a.strip_prefix("--out=") {
            out_path = Some(PathBuf::from(v));
        } else if let Some(v) = a.strip_prefix("--kernels=") {
            kernels = Some(v.to_string());
        } else {
            eprintln!("bench: unknown argument `{a}`");
            return ExitCode::from(2);
        }
    }
    let commit = git_short_sha();
    let records = match track.as_deref() {
        Some("runtime") => bench_runtime(runs, &commit),
        Some("compile") => bench_compile(runs.min(3), &commit),
        // `8e6216b`: the T1 micro suite (the M2 gate) and issue #70's two
        // IR-volume metrics. Separate tracks, because they answer
        // separate questions and the nightly lane schedules them apart.
        Some("t1") => bench_t1::run(runs.max(3), kernels.as_deref(), &commit),
        Some("irvolume") => bench_t1::irvolume(&commit),
        _ => {
            eprintln!("bench: --track=<runtime|compile|t1|irvolume> is required");
            return ExitCode::from(2);
        }
    };
    let Some(records) = records else {
        return ExitCode::FAILURE;
    };
    let out_path = out_path.unwrap_or_else(|| {
        let t = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock before epoch")
            .as_secs();
        PathBuf::from(format!(
            "bench-results/{}-{commit}-{t}.jsonl",
            track.expect("track set above")
        ))
    });
    let mut body = String::new();
    for r in &records {
        body.push_str(&r.to_string());
        body.push('\n');
    }
    if let Some(parent) = out_path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent).expect("mkdir bench output dir");
    }
    std::fs::write(&out_path, body).expect("write bench results");
    eprintln!(
        "bench: {} record(s) -> {}",
        records.len(),
        out_path.display()
    );
    ExitCode::SUCCESS
}

fn bench_runtime(runs: u32, commit: &str) -> Option<Vec<serde_json::Value>> {
    let bin_dir = Path::new("target/bench-bin");
    std::fs::create_dir_all(bin_dir).expect("mkdir bench-bin");
    let perf = perf_available();
    if !perf {
        eprintln!("bench: perf(1) not available — wall-time only (instruction counts skipped)");
    }
    let mut records = Vec::new();
    for (kernel, ops) in KERNELS {
        let dir = Path::new("bench/kernels").join(kernel);
        for (lang, config) in [("c", "cc -O3"), ("rust", "rustc -O")] {
            let bin = bin_dir.join(format!("{kernel}_{lang}"));
            let built = match lang {
                "c" => run_ok(
                    "cc",
                    &[
                        "-O3",
                        "-o",
                        bin.to_str().expect("utf8 path"),
                        dir.join("ref.c").to_str().expect("utf8 path"),
                    ],
                ),
                _ => run_ok(
                    "rustc",
                    &[
                        "-O",
                        "--edition=2024",
                        "-o",
                        bin.to_str().expect("utf8 path"),
                        dir.join("ref.rs").to_str().expect("utf8 path"),
                    ],
                ),
            };
            if !built {
                eprintln!("bench: failed to build {kernel}/{lang}");
                return None;
            }
            for _ in 0..runs {
                let out = Command::new(&bin)
                    .arg(ops.to_string())
                    .output()
                    .expect("run kernel");
                if !out.status.success() {
                    eprintln!("bench: {kernel}/{lang} exited nonzero");
                    return None;
                }
                let v: serde_json::Value =
                    serde_json::from_slice(&out.stdout).expect("kernel self-report json");
                let ns = v["ns"].as_f64().expect("ns");
                let n = v["ops"].as_f64().expect("ops");
                records.push(record(
                    kernel,
                    "runtime",
                    lang,
                    "ns_per_op",
                    ns / n,
                    "ns/op",
                    commit,
                    config,
                ));
            }
            if perf && let Some(instr) = perf_instructions(&bin, &ops.to_string()) {
                records.push(record(
                    kernel,
                    "runtime",
                    lang,
                    "instructions",
                    instr,
                    "count",
                    commit,
                    config,
                ));
            }
        }
    }
    Some(records)
}

/// Compile-track metrics over the REAL pipeline (`0a68e8c`, D5): `wolf
/// build` on a generated N-module project — clean-build wall time and
/// the **incremental single-function-edit rebuild latency** through
/// `.lu-cache` (the M3 headline metric's first honest numbers; they
/// are module-grain and deliberately ugly — c12's before/after story
/// baselines here). The sema/CTFE/WIR example micro-metrics ride
/// along unchanged.
/// The WIDE bench project: 8 modules × 8 functions whose bodies
/// are deliberately past the inliner's largest budget, so the
/// whole-program phase produces MANY clusters and the parallel codegen
/// lane has something real to measure. The narrow `nmod` chain stays
/// exactly as it was (its baselines must remain comparable) — this is
/// a second project, not a redefinition of the first.
fn bench_wide_project(proj: &Path) {
    const MODS: usize = 8;
    const FNS: usize = 8;
    const STMTS: usize = 120; // > every inline budget in the table
    let _ = std::fs::remove_dir_all(proj);
    std::fs::create_dir_all(proj).expect("mkdir wide project");
    for k in 1..=MODS {
        let dir = proj.join(format!("w{k:02}"));
        std::fs::create_dir_all(&dir).expect("mkdir module");
        let mut src = String::from("//! member: true\n");
        for j in 1..=FNS {
            src.push_str(&format!(
                "\n/// Wide body {k}.{j}.\npub fn h{k:02}{j:02}(x: int) -> int {{\n    let v0 = x + {j}\n"
            ));
            for s in 1..=STMTS {
                let op = match s % 4 {
                    0 => "+",
                    1 => "*",
                    2 => "-",
                    _ => "+",
                };
                src.push_str(&format!("    let v{s} = v{} {op} {}\n", s - 1, (s % 7) + 1));
            }
            src.push_str(&format!("    v{STMTS}\n}}\n"));
        }
        // One aggregator per module: keeps every body reachable
        // (dead-function elimination would otherwise take them).
        src.push_str("\n/// Aggregate.\npub fn agg(x: int) -> int {\n    ");
        let calls: Vec<String> = (1..=FNS).map(|j| format!("h{k:02}{j:02}(x)")).collect();
        src.push_str(&calls.join(" + "));
        src.push_str("\n}\n");
        std::fs::write(dir.join(format!("w{k:02}.lu")), src).expect("write wide module");
    }
    let uses: String = (1..=MODS).map(|k| format!("use w{k:02}\n")).collect();
    let sum: Vec<String> = (1..=MODS).map(|k| format!("w{k:02}.agg(1)")).collect();
    std::fs::write(
        proj.join("main.lu"),
        format!(
            "{uses}\nfn main() -> !int {{\n    if {} > 0 {{ 0 }} else {{ 1 }}\n}}\n",
            sum.join(" + ")
        ),
    )
    .expect("write wide main");
}

/// Scrape the whole-program counters off one `--release
/// --codegen-report` build: cross-module inlines, cross-cluster
/// inlines, imports, clusters, and the D8 dedup ratio. Deterministic
/// counts, not timings — they say what the optimizer DID, so a silent
/// loss of cross-module optimization shows up as a number, not as a
/// mystery in a wall clock.
fn whole_program_counts(
    wolf: &Path,
    entry: &Path,
    prog: &Path,
) -> Option<Vec<(&'static str, f64, &'static str)>> {
    let out = Command::new(wolf)
        .arg("build")
        .arg(entry)
        .arg("-o")
        .arg(prog)
        .arg("--release")
        .arg("--no-cache")
        .arg("--codegen-report")
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stderr).into_owned();
    // "  whole-program: N module(s) -> N cluster(s), N import(s); N
    //   cross-module inline(s), N cross-cluster"
    let wp = text.lines().find(|l| l.contains("whole-program:"))?;
    let dd = text.lines().find(|l| l.contains("dedup:"))?;
    // Label-anchored, never positional: the number immediately before
    // the label word. A stats-line reword breaks the lane loudly (the
    // metric vanishes) instead of silently reporting the wrong field.
    let before = |line: &str, label: &str| -> Option<f64> {
        let idx = line.find(label)?;
        line[..idx].split_whitespace().last()?.parse().ok()
    };
    let mut v: Vec<(&'static str, f64, &'static str)> = Vec::new();
    for (metric, label, line) in [
        ("clusters", "cluster(s)", wp),
        ("cluster_imports", "import(s)", wp),
        ("cross_module_inlines", "cross-module inline(s)", wp),
        ("cross_cluster_inlines", "cross-cluster", wp),
        ("dedup_bodies_seen", "bodies ->", dd),
        ("dedup_bodies_unique", "unique", dd),
    ] {
        if let Some(value) = before(line, label) {
            v.push((metric, value, "count"));
        }
    }
    // The tracked D8 health metric: instantiations to unique bodies.
    if let (Some(seen), Some(unique)) = (before(dd, "bodies ->"), before(dd, "unique"))
        && unique > 0.0
    {
        v.push(("dedup_ratio", seen / unique, "ratio"));
    }
    (!v.is_empty()).then_some(v)
}

fn bench_compile(runs: u32, commit: &str) -> Option<Vec<serde_json::Value>> {
    let mut records = Vec::new();
    let config = "wolf-batch-v0";
    if !run_ok(
        "cargo",
        &["build", "-p", "wolf_driver", "-p", "wolf_rt", "--quiet"],
    ) {
        return None;
    }
    // The generated project: a chain of NMOD modules (m01 → m02 → … →
    // leaf), each with one `pub fn`; main sums through the chain.
    const NMOD: usize = 12;
    let proj = Path::new("target/bench-nmod");
    let _ = std::fs::remove_dir_all(proj);
    std::fs::create_dir_all(proj).expect("mkdir bench project");
    let leaf = NMOD;
    for k in 1..=NMOD {
        let dir = proj.join(format!("m{k:02}"));
        std::fs::create_dir_all(&dir).expect("mkdir module");
        let body = if k == leaf {
            format!("//! member: true\n\npub fn f{k:02}(x: int) -> int {{\n    x + {k}\n}}\n")
        } else {
            let next = k + 1;
            format!(
                "//! member: true\nuse m{next:02}\n\npub fn f{k:02}(x: int) -> int {{\n    m{next:02}.f{next:02}(x) + {k}\n}}\n"
            )
        };
        std::fs::write(dir.join(format!("m{k:02}.lu")), body).expect("write module");
    }
    std::fs::write(
        proj.join("main.lu"),
        "use m01\n\nfn main() -> !int {\n    if m01.f01(0) > 0 { 0 } else { 1 }\n}\n",
    )
    .expect("write main");
    let wolf_exe = xtask::wolf_bin::wolf_exe();
    let wolf = wolf_exe.as_path();
    let entry = proj.join("main.lu");
    let prog = proj.join("prog");
    let wolf_build = |extra: &[&str]| -> bool {
        let mut cmd = Command::new(wolf);
        cmd.arg("build").arg(&entry).arg("-o").arg(&prog);
        cmd.args(extra);
        cmd.status().map(|s| s.success()).unwrap_or(false)
    };
    // One probe: hosts that cannot link natively (non-linux-x86-64,
    // no cc) skip the wolf metrics but keep the micro-metrics.
    if wolf_build(&[]) {
        let mut flip = false;
        for _ in 0..runs {
            // (a) clean build: no cache at all.
            let _ = std::fs::remove_dir_all(proj.join(".lu-cache"));
            let t = Instant::now();
            if !wolf_build(&[]) {
                return None;
            }
            records.push(record(
                "nmod",
                "compile",
                "wolf",
                "clean_build_wall_s",
                t.elapsed().as_secs_f64(),
                "s",
                commit,
                config,
            ));
            // (b) the M3 headline: touch ONE function body in the
            // leaf module, rebuild through the cache.
            flip = !flip;
            let expr = if flip {
                format!("{leaf} + x")
            } else {
                format!("x + {leaf}")
            };
            std::fs::write(
                proj.join(format!("m{leaf:02}"))
                    .join(format!("m{leaf:02}.lu")),
                format!(
                    "//! member: true\n\npub fn f{leaf:02}(x: int) -> int {{\n    {expr}\n}}\n"
                ),
            )
            .expect("edit leaf");
            let t = Instant::now();
            if !wolf_build(&[]) {
                return None;
            }
            records.push(record(
                "nmod",
                "compile",
                "wolf",
                "incr_rebuild_wall_s",
                t.elapsed().as_secs_f64(),
                "s",
                commit,
                config,
            ));
        }
        // (b') the Tier-R compile lane (`c650e73`, REPORT-ONLY until `8e6216b`
        // sets gates): clean release builds through the LLVM tier.
        // Skips loudly where the release toolchain (clang) is absent.
        if wolf_build(&["--release"]) {
            for _ in 0..runs {
                let _ = std::fs::remove_dir_all(proj.join(".lu-cache"));
                let t = Instant::now();
                if !wolf_build(&["--release"]) {
                    return None;
                }
                records.push(record(
                    "nmod",
                    "compile",
                    "wolf",
                    "release_clean_build_wall_s",
                    t.elapsed().as_secs_f64(),
                    "s",
                    commit,
                    config,
                ));
            }
            // (b'') the whole-program lane. Two halves:
            //
            // - PARALLEL SCALING: the same clean release build at one
            //   worker and at eight. Clusters lower independently, so
            //   the ratio is the codegen phase's scaling (contract
            //   target 4). Report-only until `8e6216b`'s variance work; the
            //   BUILDS themselves stay byte-identical either way,
            //   which the driver's `release_builds_are_reproducible`
            //   test gates.
            // - WHOLE-PROGRAM COUNTS: cross-module inlines, imports,
            //   clusters, and the D8 instantiations-to-unique-bodies
            //   ratio — the health metrics the contract tracks forever.
            let release_1t = |threads: &str| -> Option<f64> {
                let _ = std::fs::remove_dir_all(proj.join(".lu-cache"));
                let t = Instant::now();
                let ok = Command::new(wolf)
                    .arg("build")
                    .arg(&entry)
                    .arg("-o")
                    .arg(&prog)
                    .arg("--release")
                    .env("RAYON_NUM_THREADS", threads)
                    .status()
                    .map(|s| s.success())
                    .unwrap_or(false);
                ok.then(|| t.elapsed().as_secs_f64())
            };
            for _ in 0..runs {
                if let (Some(one), Some(eight)) = (release_1t("1"), release_1t("8")) {
                    records.push(record(
                        "nmod",
                        "compile",
                        "wolf",
                        "release_clean_build_1t_wall_s",
                        one,
                        "s",
                        commit,
                        config,
                    ));
                    records.push(record(
                        "nmod",
                        "compile",
                        "wolf",
                        "release_clean_build_8t_wall_s",
                        eight,
                        "s",
                        commit,
                        config,
                    ));
                }
            }
            if let Some(counts) = whole_program_counts(wolf, &entry, &prog) {
                for (metric, value, unit) in counts {
                    records.push(record(
                        "nmod", "compile", "wolf", metric, value, unit, commit, config,
                    ));
                }
            }
            // (b''') the WIDE project: enough WIR volume to partition,
            // so the parallel codegen lane measures clusters lowering
            // side by side rather than one cluster twice.
            let wide = Path::new("target/bench-wide");
            bench_wide_project(wide);
            let wentry = wide.join("main.lu");
            let wprog = wide.join("prog");
            // Returns (total wall, codegen-phase wall): the phase
            // number is what parallel scaling is ABOUT — the frontend
            // and mid-end ahead of it are serial, so a total-wall
            // ratio would understate the partition's effect.
            let wide_build = |threads: &str| -> Option<(f64, f64)> {
                let _ = std::fs::remove_dir_all(wide.join(".lu-cache"));
                let t = Instant::now();
                let out = Command::new(wolf)
                    .arg("build")
                    .arg(&wentry)
                    .arg("-o")
                    .arg(&wprog)
                    .arg("--release")
                    .arg("--verbose")
                    .env("RAYON_NUM_THREADS", threads)
                    .output()
                    .ok()?;
                if !out.status.success() {
                    return None;
                }
                let total = t.elapsed().as_secs_f64();
                let text = String::from_utf8_lossy(&out.stderr).into_owned();
                let phase = text
                    .lines()
                    .find_map(|l| l.split("unit(s) in ").nth(1))
                    .and_then(|s| s.trim_end_matches('s').parse::<f64>().ok())?;
                Some((total, phase))
            };
            if wide_build("8").is_some() {
                for _ in 0..runs {
                    if let (Some(one), Some(eight)) = (wide_build("1"), wide_build("8")) {
                        for (metric, value) in [
                            ("release_clean_build_1t_wall_s", one.0),
                            ("release_clean_build_8t_wall_s", eight.0),
                            ("release_codegen_1t_wall_s", one.1),
                            ("release_codegen_8t_wall_s", eight.1),
                        ] {
                            records.push(record(
                                "nmodwide", "compile", "wolf", metric, value, "s", commit, config,
                            ));
                        }
                    }
                }
                if let Some(counts) = whole_program_counts(wolf, &wentry, &wprog) {
                    for (metric, value, unit) in counts {
                        records.push(record(
                            "nmodwide", "compile", "wolf", metric, value, unit, commit, config,
                        ));
                    }
                }
            } else {
                eprintln!("bench: wide project did not build — parallel codegen lane skipped");
            }
        } else {
            eprintln!("bench: release tier unavailable (clang?) — Tier-R compile lane skipped");
        }
        // (c) max-RSS of one incremental rebuild, via /usr/bin/time -v.
        touch(&proj.join("m01").join("m01.lu"));
        match max_rss_kb(
            wolf.to_str().expect("utf8 path"),
            &[
                "build",
                entry.to_str().expect("utf8 path"),
                "-o",
                prog.to_str().expect("utf8 path"),
            ],
        ) {
            Some(kb) => records.push(record(
                "nmod",
                "compile",
                "wolf",
                "max_rss_kb",
                kb,
                "kB",
                commit,
                config,
            )),
            None => eprintln!("bench: /usr/bin/time unavailable — max_rss_kb skipped"),
        }
    } else {
        eprintln!("bench: native pipeline unavailable on this host — wolf compile metrics skipped");
    }
    // (c-w) the `5fb500e` cost gate: one `conform-run` sweep of the corpus per
    // run — the clean-code diagnostic path, where the warning machinery
    // (allow scan + level application) rides every file. `bench diff
    // --gate` holds this within noise of its baseline per D5: warning
    // infrastructure must cost nothing when no warning fires.
    {
        let mut sweep_files = Vec::new();
        collect_wolf_files(Path::new("corpus"), &mut sweep_files);
        sweep_files.sort();
        sweep_files.retain(|f| {
            std::fs::read_to_string(f)
                .ok()
                .and_then(|src| corpus::parse_directives(&src).ok())
                .is_some_and(|d| !d.is_member())
        });
        for _ in 0..runs {
            let t = Instant::now();
            for f in &sweep_files {
                let mut cmd = Command::new(xtask::wolf_bin::wolf_exe());
                cmd.arg("conform-run").arg(f).arg("--json");
                if let Some(root) = corpus::fixture_std_root(f) {
                    cmd.arg("--std-root").arg(root);
                }
                let _ = cmd.output();
            }
            records.push(record(
                "corpus",
                "compile",
                "wolf",
                "corpus_conform_wall_s",
                t.elapsed().as_secs_f64(),
                "s",
                commit,
                config,
            ));
        }
    }
    // (c') checker throughput (D5): bodies-checked-per-second over
    // the corpus, from wolf_sema's bench example. Skips gracefully until
    // the example exists.
    let bb = Command::new("cargo")
        .args([
            "run",
            "-p",
            "wolf_sema",
            "--example",
            "bodies_bench",
            "--quiet",
        ])
        .output();
    match bb {
        Ok(out) if out.status.success() => {
            if let Ok(v) = serde_json::from_slice::<serde_json::Value>(&out.stdout)
                && let Some(bps) = v["bodies_per_sec"].as_f64()
            {
                records.push(record(
                    "sema",
                    "compile",
                    "rust",
                    "bodies_per_sec",
                    bps,
                    "bodies/s",
                    commit,
                    config,
                ));
            }
        }
        _ => eprintln!("bench: wolf_sema bodies_bench unavailable — bodies/sec skipped"),
    }
    // (c'') comptime engine metrics (s16, D5) — skips until the example exists.
    let cb = Command::new("cargo")
        .args([
            "run",
            "-p",
            "wolf_sema",
            "--example",
            "ctfe_bench",
            "--quiet",
        ])
        .output();
    match cb {
        Ok(out) if out.status.success() => {
            if let Ok(v) = serde_json::from_slice::<serde_json::Value>(&out.stdout)
                && let Some(rate) = v["ctfe_memo_hit_rate"].as_f64()
            {
                records.push(record(
                    "sema",
                    "compile",
                    "rust",
                    "ctfe_memo_hit_rate",
                    rate,
                    "ratio",
                    commit,
                    config,
                ));
            }
        }
        _ => eprintln!("bench: wolf_sema ctfe_bench unavailable — memo rate skipped"),
    }
    // (c''') WIR construction metrics (D5): instructions built
    // per second plus the peephole hit-rate counters (fold/identity/
    // gvn/forward) — the Click §5 claim, measured. Skips gracefully
    // until the example exists.
    let wb = Command::new("cargo")
        .args([
            "run",
            "-p",
            "wolf_wir",
            "--example",
            "wir_build_bench",
            "--quiet",
        ])
        .output();
    match wb {
        Ok(out) if out.status.success() => {
            if let Ok(v) = serde_json::from_slice::<serde_json::Value>(&out.stdout) {
                for (metric, unit) in [
                    ("wir_insts_per_sec", "insts/s"),
                    ("wir_fold_hits", "hits"),
                    ("wir_identity_hits", "hits"),
                    ("wir_gvn_hits", "hits"),
                    ("wir_forward_hits", "hits"),
                    // The D8 health metric (`525c250` + `2c6980a`): instantiation
                    // requests, bodies lowered, and distinct content-
                    // hash classes post-mid-end — seen/unique is the
                    // dedup ratio. See bench/gates.json.
                    ("wir_instantiations_seen", "instantiations"),
                    ("wir_instantiations_lowered", "bodies"),
                    ("wir_instantiations_unique", "bodies"),
                    // `de9b737`: vtable demands vs distinct tables emitted —
                    // the same discipline applied to dyn dispatch data.
                    ("wir_vtables_demanded", "vtables"),
                    ("wir_vtables_unique", "vtables"),
                ] {
                    if let Some(x) = v[metric].as_f64() {
                        records.push(record(
                            "wir", "compile", "rust", metric, x, unit, commit, config,
                        ));
                    }
                }
            }
        }
        _ => eprintln!("bench: wolf_wir wir_build_bench unavailable — wir-build skipped"),
    }
    Some(records)
}

fn bench_diff(args: &[String]) -> ExitCode {
    let gate = args.iter().any(|a| a == "--gate");
    let files: Vec<&String> = args.iter().filter(|a| !a.starts_with("--")).collect();
    let [base, cand] = files.as_slice() else {
        eprintln!("bench diff: need <baseline.jsonl> <candidate.jsonl>");
        return ExitCode::from(2);
    };
    let group = |path: &str| -> BTreeMap<String, Vec<f64>> {
        let mut m: BTreeMap<String, Vec<f64>> = BTreeMap::new();
        let body = std::fs::read_to_string(path)
            .unwrap_or_else(|e| panic!("bench diff: read {path}: {e}"));
        for line in body.lines().filter(|l| !l.trim().is_empty()) {
            let v: serde_json::Value = serde_json::from_str(line).expect("jsonl record");
            let key = format!(
                "{}/{}/{}/{}",
                v["bench"].as_str().expect("bench"),
                v["track"].as_str().expect("track"),
                v["lang"].as_str().expect("lang"),
                v["metric"].as_str().expect("metric"),
            );
            m.entry(key)
                .or_default()
                .push(v["value"].as_f64().expect("value"));
        }
        m
    };
    let b = group(base);
    let c = group(cand);
    let reviewed = if args.iter().any(|a| a == "--reviewed") {
        if !gate {
            eprintln!("bench diff: --reviewed requires --gate");
            return ExitCode::from(2);
        }
        match bench_review::exceptions(&b, &c, cand) {
            Ok(rows) => rows,
            Err(e) => {
                eprintln!("bench diff: {e}; gate failed");
                return ExitCode::FAILURE;
            }
        }
    } else {
        BTreeMap::new()
    };
    let mut regressions = 0u32;
    for (key, bvals) in &b {
        let Some(cvals) = c.get(key) else {
            eprintln!("  {key}: missing from candidate");
            continue;
        };
        match stats::compare(bvals, cvals) {
            Some(stats::Verdict::Unchanged) => eprintln!("  {key}: unchanged"),
            Some(stats::Verdict::Significant { delta_pct }) => {
                // Metric polarity (`0a68e8c` fix): wall times, RSS, ns/op
                // and instruction counts are lower-is-better;
                // throughput (`*_per_sec`) and hit-rate metrics are
                // bigger-is-better — an improvement there must never
                // trip the gate.
                let metric = key.rsplit('/').next().unwrap_or("");
                let lower_is_better = !(metric.ends_with("per_sec")
                    || metric.ends_with("hit_rate")
                    || metric.ends_with("_hits"));
                let regressed = if lower_is_better {
                    delta_pct > 0.0
                } else {
                    delta_pct < 0.0
                };
                // Hardware-sensitive metrics (wall clock, RSS) swing
                // wildly across runner instances — the first gate trip
                // was max_rss +37.8% on an xtask-only commit, beside
                // wall times "improving" 60% (reports/10 §measurement:
                // no variance floor, no credible gate). They stay
                // REPORTED but do not gate until `8e6216b`'s methodology
                // lands; deterministic counters and rates keep gating.
                // Deterministic = same input, same number, any machine
                // (hit counts, memo rates). Everything wall-derived —
                // including per_sec throughput, which swung +78.7% then
                // -32.7% across two runs of sibling commits — is
                // hardware-sensitive and reports without gating.
                let deterministic = metric.ends_with("_hits") || metric.ends_with("hit_rate");
                let hw_sensitive = !deterministic;
                let dir = if regressed { "REGRESSED" } else { "improved" };
                let tag = if regressed && hw_sensitive {
                    " (report-only: hardware-sensitive, no variance floor yet)"
                } else {
                    ""
                };
                eprintln!("  {key}: {dir} {delta_pct:+.1}%{tag}");
                if regressed && !hw_sensitive {
                    if let Some(reason) = reviewed.get(key) {
                        eprintln!("bench diff: EXCEPTION APPLIED {key} {reason}");
                    } else {
                        regressions += 1;
                    }
                }
            }
            None => eprintln!("  {key}: empty sample"),
        }
    }
    if gate && regressions > 0 {
        eprintln!("bench diff: {regressions} significant regression(s) — gate failed");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

#[allow(clippy::too_many_arguments)]
fn record(
    bench: &str,
    track: &str,
    lang: &str,
    metric: &str,
    value: f64,
    unit: &str,
    commit: &str,
    config: &str,
) -> serde_json::Value {
    serde_json::json!({
        "bench": bench, "track": track, "lang": lang, "metric": metric,
        "value": value, "unit": unit, "commit": commit, "config": config,
        "style": style_version(),
    })
}

// ------------------------------------------------------------------ fuzz --

/// Build the fuzz scaffold if cargo-fuzz (nightly) is available; the
/// scaffold itself always exists so adding a target is a five-line diff.
fn fuzz_smoke() -> ExitCode {
    let available = Command::new("cargo")
        .args(["fuzz", "--version"])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false);
    if !available {
        eprintln!("fuzz-smoke: cargo-fuzz not installed — scaffold present, smoke skipped");
        eprintln!(
            "fuzz-smoke: CI runs this with nightly (s02); install with `cargo install cargo-fuzz`"
        );
        return ExitCode::SUCCESS;
    }
    if run_ok("cargo", &["fuzz", "build", "--fuzz-dir", "fuzz"]) {
        eprintln!("fuzz-smoke: all targets build");
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

// -------------------------------------------------------------- fmt-fuzz --

/// The formatter's idempotence hunt, stable-Rust and CI-runnable: a
/// corpus-seeded, SplitMix64-driven mutation loop over
/// `wolf_fmt`'s invariants (the loop itself is
/// `crates/wolf_fmt/examples/fmt_fuzz.rs` — xtask depends on no
/// workspace crate, so it drives the example as a subprocess).
///
/// Every fmt idempotence class found so far has been a comment-layout
/// class, and comments only appear in bulk in *real programs*: seeding
/// from the corpus rather than from bytes is why this loop out-finds
/// the nightly's libFuzzer lane by roughly an order of magnitude on the
/// same well.
///
/// `--ci` is the bounded, fixed-count slice `cargo xtask ci` runs; a
/// bare invocation defaults to a ten-second local sweep, and the
/// nightly hands it `--seconds=` in the hours. Every finding is
/// minimized and printed; a bare run exits nonzero on any of them,
/// while `--ci` fails only on the classes that must never bend (see
/// `--allow-open` in the loop's own docs).
fn fmt_fuzz(args: &[String]) -> ExitCode {
    if !run_ok(
        "cargo",
        &[
            "build",
            "--release",
            "-p",
            "wolf_fmt",
            "--example",
            "fmt_fuzz",
        ],
    ) {
        eprintln!("fmt-fuzz: failed to build the loop");
        return ExitCode::FAILURE;
    }
    let ci = args.iter().any(|a| a == "--ci");
    let mut pass: Vec<String> = args.iter().filter(|a| *a != "--ci").cloned().collect();
    if ci {
        // A fixed case count (not a clock) so the lane costs the same
        // on every machine, and `--allow-open` because the layout well
        // is not dry yet: CI holds the invariants that must never bend
        // — no panic, no lost comment, no changed tree, no fallback
        // that rewrote its input — and reports the convergence classes
        // still banked. The nightly runs the long sweep.
        pass.push("--cases=60000".to_string());
        pass.push("--seed=63".to_string());
        pass.push("--allow-open".to_string());
    }
    // The loop is where cargo built it (the follow-up to wolf-lang#1187),
    // and a loop that cannot be started is that, never a finding.
    let fuzz = match xtask::wolf_bin::require_file(
        "fmt-fuzz",
        "fuzzer",
        xtask::wolf_bin::release(&format!(
            "examples/fmt_fuzz{}",
            std::env::consts::EXE_SUFFIX
        )),
        "build it with `cargo build --release -p wolf_fmt --example fmt_fuzz`",
    ) {
        Ok(f) => f,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::FAILURE;
        }
    };
    eprintln!("fmt-fuzz: running {}", fuzz.display());
    let ok = match Command::new(&fuzz).args(&pass).status() {
        Ok(s) => s.success(),
        Err(e) => {
            eprintln!("fmt-fuzz: cannot run {}: {e}", fuzz.display());
            return ExitCode::FAILURE;
        }
    };
    if ok {
        eprintln!("fmt-fuzz: invariants held");
        ExitCode::SUCCESS
    } else {
        eprintln!("fmt-fuzz: findings above — minimize, fix, and bank the fixture in");
        eprintln!(
            "          crates/wolf_fmt/tests/regressions/ (unfixed/ for a banked-but-open class)"
        );
        ExitCode::FAILURE
    }
}

// ---------------------------------------------------------- spec-extract --

/// Extract the normative EBNF from spec/01-grammar.md into
/// spec/grammar.ebnf; `--check` verifies sync instead of writing (CI).
fn spec_extract(check: bool) -> ExitCode {
    // link pass first: dangling cross-references fail regardless of mode
    // Derived from `NS_OWNERS`, never hand-listed (#246): a document
    // that owns a registered namespace and is absent from this list is
    // read by nothing, so its anchors are declared and never published.
    let names = xtask::spec::spec_docs();
    let bodies: Vec<(String, String)> = names
        .iter()
        .filter_map(|n| {
            std::fs::read_to_string(Path::new("spec").join(n))
                .ok()
                .map(|b| (n.to_string(), b))
        })
        .collect();
    let docs: Vec<(&str, &str)> = bodies
        .iter()
        .map(|(n, b)| (n.as_str(), b.as_str()))
        .collect();
    let link_errors = xtask::spec::link_check(&docs);
    if !link_errors.is_empty() {
        for e in &link_errors {
            eprintln!("spec-extract: {e}");
        }
        return ExitCode::FAILURE;
    }
    // anchors.json — the machine-readable clause registry [conf.anchor.index]
    let index = xtask::spec::anchor_index(&docs);
    let anchors_json = serde_json::to_string_pretty(&serde_json::json!({
        "version": 1,
        "anchors": index,
    }))
    .expect("serialize anchors")
        + "\n";
    let anchors_path = Path::new("spec/anchors.json");
    if check {
        let on_disk = std::fs::read_to_string(anchors_path).unwrap_or_default();
        if on_disk != anchors_json {
            eprintln!(
                "spec-extract: spec/anchors.json OUT OF SYNC — run `cargo xtask spec-extract`"
            );
            return ExitCode::FAILURE;
        }
    } else {
        std::fs::write(anchors_path, &anchors_json).expect("write anchors.json");
        eprintln!(
            "spec-extract: wrote spec/anchors.json ({} anchors)",
            index.len()
        );
    }
    let md = std::fs::read_to_string("spec/01-grammar.md").expect("read spec/01-grammar.md");
    let extracted = xtask::spec::extract_ebnf(&md);
    let out = Path::new("spec/grammar.ebnf");
    if check {
        let on_disk = std::fs::read_to_string(out).unwrap_or_default();
        if on_disk == extracted {
            eprintln!("spec-extract: spec/grammar.ebnf is in sync");
            ExitCode::SUCCESS
        } else {
            eprintln!("spec-extract: OUT OF SYNC — run `cargo xtask spec-extract`");
            ExitCode::FAILURE
        }
    } else {
        std::fs::write(out, &extracted).expect("write spec/grammar.ebnf");
        eprintln!(
            "spec-extract: wrote spec/grammar.ebnf ({} bytes)",
            extracted.len()
        );
        ExitCode::SUCCESS
    }
}

// ----------------------------------------------------------- doc-catalog --

/// The documentation generator's own catalog gate — `diag-catalog`'s
/// sibling (`de9ad24`). `docs/api/` is the generated documentation of the `de9ad24`
/// doc fixture, and it is a REVIEWED artifact: the format of a published
/// page, in the repository, diffable in a pull request. CI regenerates
/// it into memory and compares byte-for-byte, so a change to the
/// renderer that nobody reviewed cannot land.
///
/// `cargo xtask doc-catalog` rewrites it; `--check` verifies it.
fn doc_catalog(check: bool) -> ExitCode {
    let fixture = "crates/wolf_doc/fixtures/pkg";
    let out = "docs/api";
    if !Path::new(fixture).is_dir() {
        eprintln!("doc-catalog: the doc fixture is missing at {fixture}");
        return ExitCode::FAILURE;
    }
    let mut args = vec![
        "run",
        "-q",
        "-p",
        "wolf_driver",
        "--",
        "doc",
        fixture,
        "--out",
        out,
    ];
    if check {
        args.push("--check");
    }
    // The doc fixture's own coverage is deliberately incomplete (an
    // undocumented item and a doctest-less one), so the burn-down list
    // has something to print; `--require-docs` is therefore NOT passed
    // here. The gate this step enforces is byte-stability of the output.
    let status = Command::new("cargo").args(&args).status();
    match status {
        Ok(s) if s.success() => {
            eprintln!(
                "doc-catalog: docs/api is the generated documentation of {fixture}{}",
                if check {
                    " and is in sync"
                } else {
                    " (rewritten)"
                }
            );
            ExitCode::SUCCESS
        }
        Ok(_) => {
            eprintln!(
                "doc-catalog: docs/api OUT OF SYNC — run `cargo xtask doc-catalog` and \
                 review the diff (generated documentation is a reviewed artifact)"
            );
            ExitCode::FAILURE
        }
        Err(e) => {
            eprintln!("doc-catalog: cannot run the driver: {e}");
            ExitCode::FAILURE
        }
    }
}

// ---------------------------------------------------------- diag-catalog --

/// Generate docs/diagnostics.md from wolf_diag's registry and verify the
/// fixture rule: every registered code appears in ≥1 committed snapshot
/// (an early hook, armed for real later). `--check` verifies sync.
fn diag_catalog(check: bool) -> ExitCode {
    if !diag_voice() {
        return ExitCode::FAILURE;
    }
    let registry = std::fs::read_to_string("crates/wolf_diag/src/registry.rs")
        .expect("read wolf_diag registry");
    // Parse the rigid one-entry-per-code format:
    //   code!(E0101, "summary", r#" explanation "#);
    let mut entries: Vec<(String, String, String)> = Vec::new();
    let mut rest = registry.as_str();
    let mut consumed = 0usize;
    while let Some(pos) = rest.find("code!(") {
        let abs = consumed + pos;
        rest = &rest[pos + 6..];
        consumed = abs + 6;
        // skip the macro-definition template line (starts with `$`)
        if rest.trim_start().starts_with('$') {
            continue;
        }
        // A `code!(` inside a comment documents the format; it is not a
        // declaration. The module doc comment's example was harvested as
        // a real code and published `E0101 - one-line summary` into the
        // catalog, a page users read.
        let line_start = registry[..abs].rfind('\n').map(|i| i + 1).unwrap_or(0);
        if registry[line_start..abs].trim_start().starts_with("//") {
            continue;
        }
        let Some((code, after)) = rest.split_once(',') else {
            continue;
        };
        let code = code.trim().to_string();
        if !code.starts_with('E') && !code.starts_with('W') {
            continue;
        }
        let Some(sq_start) = after.find('"') else {
            continue;
        };
        let Some(sq_len) = after[sq_start + 1..].find('"') else {
            continue;
        };
        let summary = after[sq_start + 1..sq_start + 1 + sq_len].to_string();
        let Some(ex_start) = after.find("r#\"") else {
            continue;
        };
        let Some(ex_len) = after[ex_start + 3..].find("\"#") else {
            continue;
        };
        let explanation = after[ex_start + 3..ex_start + 3 + ex_len]
            .trim()
            .to_string();
        entries.push((code, summary, explanation));
        consumed = registry.len() - after.len();
        rest = after;
    }
    if entries.is_empty() {
        eprintln!("diag-catalog: no code! entries found — registry format changed?");
        return ExitCode::FAILURE;
    }
    entries.sort();
    // Fixture rule: each code appears in at least one committed snapshot.
    let mut snaps = Vec::new();
    for krate in std::fs::read_dir("crates").expect("crates dir").flatten() {
        collect_snap_files(&krate.path().join("tests").join("snapshots"), &mut snaps);
    }
    snaps.sort(); // read_dir order is filesystem-dependent; the catalog is not
    let all_snaps: Vec<(PathBuf, String)> = snaps
        .into_iter()
        .map(|p| {
            let body = std::fs::read_to_string(&p).unwrap_or_default();
            (p, body)
        })
        .collect();
    let mut bad = 0u32;
    let mut body = String::from(
        "# Wolf diagnostics catalog\n\nGENERATED by `cargo xtask diag-catalog` \
         from `crates/wolf_diag/src/registry.rs` — do not edit.\nEvery code is a \
         reviewed artifact: it ships with an explanation (`wolf --explain`) and \
         at least one snapshot fixture (CI-enforced).\n",
    );
    for (code, summary, explanation) in &entries {
        let fixtures: Vec<String> = all_snaps
            .iter()
            .filter(|(_, s)| s.contains(code.as_str()))
            .map(|(p, _)| p.display().to_string())
            .collect();
        // A RETIRED code is one the compiler no longer emits, so it
        // CANNOT carry a fixture and the rule above cannot apply to it
        // (wolf-lang#410, wolf-lang#387). Until this exemption a retired number
        // stayed green only while some snapshot happened to quote it in
        // prose: E1015 rode on a corpus file's doc comment, and the
        // lexer snapshot TRUNCATES long comments, so rewording an
        // unrelated paragraph could turn this gate red with nothing
        // about any diagnostic having changed. A retired number is kept
        // forever and never reused, so it is published with its
        // explanation and no fixture.
        let retired = summary.starts_with("RETIRED");
        if fixtures.is_empty() && !retired {
            eprintln!(
                "diag-catalog: {code}: no snapshot fixture — every diagnostic is a reviewed artifact"
            );
            bad += 1;
        }
        body.push_str(&format!(
            "\n## {code} — {summary}\n\n{explanation}\n\nFixtures: {}\n",
            if fixtures.is_empty() {
                if retired {
                    "NONE (retired — the compiler no longer emits this code)".to_string()
                } else {
                    "NONE".to_string()
                }
            } else {
                fixtures.join(", ")
            }
        ));
    }
    // The corpus half of the gate (`04daf40`). Everything above runs one way
    // — registry to page — which is why a corpus file could pin a code
    // that existed nowhere and leave the gate green. A pinned code is a
    // dependency on the compiler's behaviour, so it must be a code the
    // compiler can emit, or a forward pin that admits it is not one.
    let documented: BTreeSet<String> = entries.iter().map(|(c, _, _)| c.clone()).collect();
    let mut corpus_files = Vec::new();
    collect_wolf_files(Path::new("corpus"), &mut corpus_files);
    corpus_files.sort();
    let mut pins: Vec<corpus::Pin> = Vec::new();
    for f in &corpus_files {
        let Ok(src) = std::fs::read_to_string(f) else {
            continue;
        };
        let Ok(d) = corpus::parse_directives(&src) else {
            continue; // `xtask corpus` owns the parse errors; do not double-report
        };
        for code in d.pinned_codes() {
            pins.push(corpus::Pin {
                code: code.to_string(),
                file: f.display().to_string(),
                forward: d.forward.clone(),
            });
        }
    }
    let (forward_pins, unbacked) = corpus::audit_pins(&pins, &documented);
    for pin in &unbacked {
        eprintln!(
            "diag-catalog: {}: pins `{}`, which no diagnostic emits and no catalog entry \
             describes — register the code, or mark the file `//! forward: <what is missing>` \
             if it pins behaviour that is not implemented yet",
            pin.file, pin.code,
        );
        bad += 1;
    }
    // Published, not merely tolerated: a code the corpus depends on and
    // the compiler cannot produce is something a reader of the catalog
    // is entitled to find there, under its own heading, saying so.
    if !forward_pins.is_empty() {
        body.push_str(
            "\n## Forward pins\n\nCodes the corpus pins that this compiler does not emit \
             yet. Each one is an intention recorded against a construct that is not \
             implemented — the behaviour we mean to have, not behaviour we enforce today. \
             They are not part of the count above.\n\n",
        );
        for pin in &forward_pins {
            body.push_str(&format!(
                "- `{}` — {} (not implemented: {})\n",
                pin.code,
                pin.file,
                pin.forward.as_deref().unwrap_or(""),
            ));
        }
    }
    if bad > 0 {
        return ExitCode::FAILURE;
    }
    // The philosophy page (c16): docs/warnings.md carries the severity
    // contract and escape-hatch etiquette as prose, then the full
    // W-catalog generated from the same registry — the audit hook the
    // v1 diagnostics-polish pass extends (its warning-posture review
    // walks exactly this page, and `--check` keeps it honest in CI).
    let mut warn_body = String::from(WARNINGS_PREAMBLE);
    let mut warn_count = 0usize;
    for (code, summary, explanation) in &entries {
        if !code.starts_with('W') {
            continue;
        }
        warn_count += 1;
        warn_body.push_str(&format!("\n## {code} — {summary}\n\n{explanation}\n"));
    }
    let out = Path::new("docs/diagnostics.md");
    let warn_out = Path::new("docs/warnings.md");
    if check {
        let on_disk = std::fs::read_to_string(out).unwrap_or_default();
        if on_disk != body {
            eprintln!(
                "diag-catalog: docs/diagnostics.md OUT OF SYNC — run `cargo xtask diag-catalog`"
            );
            return ExitCode::FAILURE;
        }
        let warn_disk = std::fs::read_to_string(warn_out).unwrap_or_default();
        if warn_disk != warn_body {
            eprintln!(
                "diag-catalog: docs/warnings.md OUT OF SYNC — run `cargo xtask diag-catalog`"
            );
            return ExitCode::FAILURE;
        }
        eprintln!(
            "diag-catalog: {} codes ({warn_count} warnings), all with fixtures, catalogs in sync; \
             the corpus pins {} of them, plus {} forward pin(s) on codes nothing emits yet",
            entries.len(),
            pins.iter()
                .map(|p| &p.code)
                .filter(|c| documented.contains(*c))
                .collect::<BTreeSet<_>>()
                .len(),
            forward_pins.len(),
        );
    } else {
        std::fs::create_dir_all("docs").expect("mkdir docs");
        std::fs::write(out, body).expect("write catalog");
        std::fs::write(warn_out, warn_body).expect("write warnings page");
        eprintln!(
            "diag-catalog: wrote docs/diagnostics.md ({} codes) and docs/warnings.md ({warn_count} warnings)",
            entries.len()
        );
    }
    ExitCode::SUCCESS
}

// ------------------------------------------------------------- voice ---

/// Call sites whose string arguments are read by a *user*: the
/// diagnostic engine's prose builders, and the honest-refusal templates
/// that print as "cannot compile this yet — {construct}".
const PROSE_SITES: &[&str] = &[
    ".with_note(",
    ".with_label(",
    ".with_help(",
    ".with_secondary(",
    ".with_suggestion(",
    "Diagnostic::error(",
    "Diagnostic::warning(",
    ".refuse(",
    "gap!(",
    "construct:",
];

/// Files whose every string literal ends up in a user's working tree:
/// the generated headers of files the tools write and the user commits.
const EMITTER_FILES: &[&str] = &["crates/wolf_pkg/src/lock.rs"];

/// `sNN`, `cNN`, `isNN`: a lowercase marker (`s`, `c`, or `is`) followed
/// by exactly two digits, standing alone. Spec anchors
/// (`[mem.ub.defined]`) and D-numbered decisions are public vocabulary
/// and stay; so does anything with three digits or a letter attached.
fn internal_id(text: &str) -> Option<String> {
    let b = text.as_bytes();
    for i in 0..b.len() {
        let (mark, digits) = if b[i..].starts_with(b"is") {
            (2, &b[i + 2..])
        } else if b[i] == b's' || b[i] == b'c' {
            (1, &b[i + 1..])
        } else {
            continue;
        };
        let boundary_ok = i == 0 || !(b[i - 1].is_ascii_alphanumeric() || b[i - 1] == b'_');
        if !boundary_ok || digits.len() < 2 {
            continue;
        }
        let two = digits[0].is_ascii_digit() && digits[1].is_ascii_digit();
        let closed = digits.len() == 2 || !(digits[2].is_ascii_alphanumeric() || digits[2] == b'_');
        if two && closed {
            return Some(text[i..i + mark + 2].to_string());
        }
    }
    None
}

/// Contents of the string literals starting at `i`, joined. `single`
/// takes the first literal only (for `construct:`-style fields);
/// otherwise literals are gathered until the call's parens rebalance,
/// which picks up `format!(…)` arguments and `\`-continued lines.
fn literal_run(b: &[u8], mut i: usize, single: bool) -> String {
    let mut depth = 1i32;
    let mut out: Vec<u8> = Vec::new();
    let limit = (i + 4096).min(b.len());
    while i < limit && depth > 0 {
        match b[i] {
            b'"' => {
                i += 1;
                while i < b.len() && b[i] != b'"' {
                    if b[i] == b'\\' {
                        i += 2;
                    } else {
                        out.push(b[i]);
                        i += 1;
                    }
                }
                i += 1;
                if single {
                    break;
                }
                out.push(b' ');
                continue;
            }
            b'(' => depth += 1,
            b')' => depth -= 1,
            _ => {}
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The voice gate: no internal identifier may reach a reader.
///
/// wolf_diag's own unit test covers `--explain` summaries and
/// explanations, but the leaks that actually shipped lived in the text
/// it cannot see — a note built in wolf_pkg, a refusal template in
/// wolf_sema, and the header the lockfile writer stamps into every
/// user's version control. This walks all three: the prose builders'
/// string arguments across every compiler crate, the generated catalog
/// pages, and every literal in the files that write user artifacts.
fn diag_voice() -> bool {
    let mut bad: Vec<String> = Vec::new();
    let mut checked = 0usize;

    let mut files = Vec::new();
    for krate in std::fs::read_dir("crates").expect("crates dir").flatten() {
        collect_rs_files(&krate.path().join("src"), &mut files);
    }
    files.sort();
    for f in &files {
        // The registry has its own test, and its prose is r#"…"# raw
        // strings this scanner deliberately does not read.
        if f.ends_with("registry.rs") {
            continue;
        }
        let body = std::fs::read_to_string(f).unwrap_or_default();
        // `#[cfg(test)]` prose is not read by users.
        let body = match body.find("\n#[cfg(test)]") {
            Some(i) => &body[..i],
            None => &body[..],
        };
        let emitter = EMITTER_FILES
            .iter()
            .any(|e| f.to_string_lossy().replace('\\', "/").ends_with(e));
        let b = body.as_bytes();
        for site in PROSE_SITES {
            let mut from = 0usize;
            while let Some(j) = body[from..].find(site) {
                let at = from + j;
                from = at + site.len();
                let text = literal_run(b, from, *site == "construct:");
                checked += 1;
                if let Some(id) = internal_id(&text) {
                    bad.push(format!(
                        "{}:{}: internal identifier `{id}` in reader-facing prose: {}",
                        f.display(),
                        body[..at].lines().count(),
                        text.trim().chars().take(90).collect::<String>()
                    ));
                }
            }
        }
        if emitter {
            // Every literal, not only the diagnostic ones: this file
            // writes a header into a file the user commits.
            let mut i = 0usize;
            while i < b.len() {
                if b[i] == b'"' {
                    let text = literal_run(b, i, true);
                    checked += 1;
                    if let Some(id) = internal_id(&text) {
                        bad.push(format!(
                            "{}:{}: internal identifier `{id}` in a generated header: {}",
                            f.display(),
                            body[..i].lines().count(),
                            text.trim().chars().take(90).collect::<String>()
                        ));
                    }
                    i += 1 + text.len() + 1;
                    continue;
                }
                i += 1;
            }
        }
    }

    // The generated pages are product too.
    for page in ["docs/diagnostics.md", "docs/warnings.md"] {
        let body = std::fs::read_to_string(page).unwrap_or_default();
        for (n, line) in body.lines().enumerate() {
            checked += 1;
            if let Some(id) = internal_id(line) {
                bad.push(format!(
                    "{page}:{}: internal identifier `{id}` on a catalog page: {}",
                    n + 1,
                    line.trim().chars().take(90).collect::<String>()
                ));
            }
        }
    }

    for b in &bad {
        eprintln!("diag-catalog: voice: {b}");
    }
    if bad.is_empty() {
        eprintln!("diag-catalog: voice: {checked} reader-facing strings carry no internal ids");
        true
    } else {
        eprintln!(
            "diag-catalog: voice: {} leak(s) — sprint and campaign ids are ours, not the reader's",
            bad.len()
        );
        false
    }
}

/// The hand-written half of docs/warnings.md (the generated W-catalog
/// follows it). Prose changes happen here, never in the output file.
const WARNINGS_PREAMBLE: &str = "\
# Wolf warnings — the philosophy, and the catalog

GENERATED by `cargo xtask diag-catalog` from
`crates/wolf_diag/src/registry.rs` — do not edit. The prose lives in
`xtask/src/main.rs`; the per-code entries are the registry's.

## The severity contract

An **error** rejects meaning: the program has none, so an error cannot
be allowed, denied, or configured away. A **warning** marks a program
that is legal and inadvisable — every W-code cites a concrete recorded
hazard or a house idiom rule, never \"might be slow someday\"
(spec/01 §9; D22). Warnings are mined from what actually bit people:
each entry's rationale names the wound, and a warning that stops
earning its keep is deleted rather than ignored. Idiom-arbiter codes
mechanize the written API conventions — \"idiomatic wolf\" is
checkable, not tribal.

## Levels, and who outranks whom

Every warning is leveled: `allow` drops it, `warn` reports it, `deny`
reports it at error severity and fails the build (the code stays
`W####`, and a note names the rule so the reader knows the rejection
is configuration, not semantics). Three sources set levels, most local
first:

1. **`#[allow(w1301)]` in the source** — item-granular, part of the
   program, honored by every consumer;
2. **CLI flags** — `--allow/--warn/--deny <sel>`, `--deny-warnings`;
3. **the manifest** — `lints.<level> = sel, …` in `wolf.pkg`.

Selectors are one code (`W1301`), a family (`W13xx`), or `warnings`.
Specificity wins (code over family over all); among equals the last
rule set wins, and CLI rules are appended after manifest rules on
purpose.

## Escape-hatch etiquette

Allow **locally** and **with a reason**: an `#[allow]` sits on the one
item that earns it, next to a comment saying why the shape is
deliberate. Package-wide allows in the manifest are for staged
adoption, not permanent silence. **CI posture is deny**: a tree that
is warning-clean stays warning-clean by decree (`--deny-warnings`),
and this repository's own corpus holds itself to exactly that bar. A
warning everyone silences is a bug in the catalog — file it; the
catalog answers by fixing the lint or retiring the number (retired
numbers are never reused).

## Fix-its, and what `wolf fix` will touch

Warnings carry mechanical fixes where one exists. Only
**machine-applicable** suggestions are ever applied by `wolf fix` —
a fix is machine-applicable only when the toolchain can prove every
affected site is rewritten (W1002 rewrites the declaration and every
call site together, and downgrades itself to a suggestion when a call
site is not provably safe to touch). Everything else renders as a
`help:` the author applies by hand.

## Cross-implementation posture

The differential protocol's record carries a `warnings` array
(`[proto.record.warn]`), and warning parity grows lint-by-lint:
syntax- and name-level lints are shared-analysis (the reference
interpreter can implement them), type/memory/concurrency lints are
compiler-only until it grows the analysis — absence is honest, never
a divergence. `#[allow]` is part of the program and suppresses
identically on both sides.

---

# The W-catalog
";

fn collect_snap_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let p = entry.path();
        if p.is_dir() {
            collect_snap_files(&p, out);
        } else if p.extension().is_some_and(|e| e == "snap") {
            out.push(p);
        }
    }
}

// ---------------------------------------------------------------- fmt-lu --

/// Canonical-style gate: every `.lu` file in the tree passes
/// `wolf fmt --check`. Runs through the driver so xtask stays independent
/// of compiler crates. `[gram.fmt.canon]`'s one exception: a witness
/// whose header declares `//! fmt: relaid` pins a source layout the
/// formatter re-lays (wolf-lang#276's leading-`else` witnesses), so the
/// driver reports it and this gate reads past it — and the fix-up hint
/// names files, never `wolf fmt corpus`, which would re-lay them.
fn fmt_lu() -> ExitCode {
    if !run_ok("cargo", &["build", "-p", "wolf_driver", "--quiet"]) {
        eprintln!("fmt-lu: failed to build wolf");
        return ExitCode::FAILURE;
    }
    let wolf = match xtask::wolf_bin::require("fmt-lu") {
        Ok(w) => w,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::FAILURE;
        }
    };
    let mut files = Vec::new();
    collect_wolf_files(Path::new("corpus"), &mut files);
    let mut relaid = 0usize;
    let mut refusals = 0usize;
    let mut bad = 0usize;
    for f in &files {
        let out = match Command::new(&wolf).args(["fmt", "--check"]).arg(f).output() {
            Ok(out) => out,
            Err(e) => {
                eprintln!("fmt-lu: {}: {e}", f.display());
                return ExitCode::FAILURE;
            }
        };
        if out.status.success() {
            continue;
        }
        let stderr = String::from_utf8_lossy(&out.stderr);
        let codes: BTreeSet<&str> = stderr
            .lines()
            .filter_map(|l| l.strip_prefix("error["))
            .filter_map(|l| l.split_once(']').map(|(code, _)| code))
            .collect();
        // #506: a deliberate parser counter-example must refuse with the
        // parser's actual codes, not be blessed as canonical. Source-local
        // parsing matters: `phase: parse` also includes resolver refusals,
        // and broken member files can have no header of their own.
        if out.status.code() == Some(1) && !codes.is_empty() {
            let record = Command::new(&wolf)
                .args(["conform-run", "--json", "--phase=parse"])
                .arg(f)
                .output()
                .ok()
                .filter(|o| o.status.success())
                .and_then(|o| serde_json::from_slice::<serde_json::Value>(&o.stdout).ok());
            if let Some(record) = record
                && let Some(ds) = record["diagnostics"].as_array()
                && !ds.is_empty()
                && ds
                    .iter()
                    .all(|d| d["code"].as_str().is_some_and(|c| codes.contains(c)))
                && matches!(record["phase_reached"].as_str(), Some("lex" | "parse"))
            {
                refusals += 1;
                continue;
            }
        }
        let is_relaid = std::fs::read_to_string(f)
            .ok()
            .and_then(|src| corpus::parse_directives(&src).ok())
            .is_some_and(|d| d.relaid);
        if out.status.code() == Some(1)
            && is_relaid
            && codes.is_empty()
            && stderr.lines().all(|l| l.starts_with("wolf fmt --check: "))
        {
            relaid += 1;
            continue;
        }
        bad += 1;
        eprint!("{stderr}");
    }
    eprintln!(
        "fmt-lu: {} file(s), {refusals} parser refusals verified, {relaid} relaid witnesses, {bad} unexpected failures",
        files.len()
    );
    if bad == 0 {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

// ---------------------------------------------------------- fmt-fixpoint --

/// `xtask fmt-fixpoint [<file.lu>…]` — the corpus format gate's
/// fixed-point half (wolf-lang#825, wolf-lang#809; yew G22): `wolf fmt` twice
/// over every corpus file and every `.lu` file of the std this wolf
/// ships (the wolf-std commit STD-PIN names, fetched as `dist` fetches
/// it) and every fixture of the formatter's own regression corpus
/// (`crates/wolf_fmt/tests/regressions/`, the classes it has closed),
/// and the second pass changes nothing. `fmt-lu` asks whether the
/// committed corpus is canonical; this asks whether canonical is a
/// place the formatter stops — a question `fmt-lu` cannot see, since a
/// file that a second pass changes can be committed in either layout
/// and `--check` accepts whichever `wolf fmt` last wrote. The `fmt:
/// relaid` witnesses are formatted too: their source is not canonical
/// by design, their formatting must still be a fixed point
/// (`[gram.fmt.canon]`). Paths given are formatted as well, never
/// instead: a lane points the gate at a file from another repository
/// (yew's `src/term_render_test.lu` at 688613c was red here before the
/// fix). Through the `wolf` binary on stdin, as an editor's save hook
/// calls it; a pass that exits nonzero on a file with syntax errors is
/// still a pass whose output is compared.
/// The formatter's regression corpus, read by [`fmt_fixpoint`].
const FMT_REGRESSIONS: &str = "crates/wolf_fmt/tests/regressions";

fn fmt_fixpoint(args: &[String]) -> ExitCode {
    if !run_ok("cargo", &["build", "-p", "wolf_driver", "--quiet"]) {
        eprintln!("fmt-fixpoint: failed to build wolf");
        return ExitCode::FAILURE;
    }
    let wolf = match xtask::wolf_bin::require("fmt-fixpoint") {
        Ok(w) => w,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::FAILURE;
        }
    };
    let mut corpus_files = Vec::new();
    collect_wolf_files(Path::new("corpus"), &mut corpus_files);
    corpus_files.sort();
    let pin = match std::fs::read_to_string(STD_PIN_FILE)
        .map_err(|e| format!("read {STD_PIN_FILE}: {e}"))
        .and_then(|t| parse_std_pin(&t))
    {
        Ok(p) => p,
        Err(e) => {
            eprintln!("fmt-fixpoint: {e}");
            return ExitCode::FAILURE;
        }
    };
    let std_dir = match std_checkout(&pin) {
        Ok(d) => d.join("std"),
        Err(e) => {
            eprintln!("fmt-fixpoint: the std at the pin: {e}");
            return ExitCode::FAILURE;
        }
    };
    let mut std_files = Vec::new();
    collect_wolf_files(&std_dir, &mut std_files);
    std_files.sort();
    // The closed classes only: `unfixed/` banks the open ones, which
    // are not fixed points by definition.
    let mut regressions: Vec<PathBuf> = std::fs::read_dir(FMT_REGRESSIONS)
        .map(|rd| {
            rd.flatten()
                .map(|e| e.path())
                .filter(|p| p.is_file() && p.extension().is_some_and(|x| x == "lu"))
                .collect()
        })
        .unwrap_or_default();
    regressions.sort();
    if corpus_files.len() < 50 || std_files.len() < 50 || regressions.len() < 20 {
        eprintln!(
            "fmt-fixpoint: {} corpus, {} std and {} regression file(s) — a tree went missing",
            corpus_files.len(),
            std_files.len(),
            regressions.len()
        );
        return ExitCode::FAILURE;
    }
    let extra: Vec<PathBuf> = args.iter().map(PathBuf::from).collect();
    let pass = |src: &[u8]| -> Result<Vec<u8>, String> {
        use std::io::Write as _;
        let mut child = Command::new(&wolf)
            .args(["fmt", "-"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .spawn()
            .map_err(|e| format!("wolf fmt -: {e}"))?;
        let mut stdin = child.stdin.take().expect("piped");
        let src = src.to_vec();
        let writer = std::thread::spawn(move || stdin.write_all(&src));
        let out = child
            .wait_with_output()
            .map_err(|e| format!("wolf fmt -: {e}"))?;
        let _ = writer.join();
        match out.status.code() {
            Some(_) => Ok(out.stdout),
            None => Err("wolf fmt - died without an exit code".to_string()),
        }
    };
    let mut bad = 0usize;
    let groups: [(&str, &[PathBuf]); 4] = [
        ("corpus", &corpus_files),
        ("std", &std_files),
        ("fmt regressions", &regressions),
        ("named", &extra),
    ];
    for (group, files) in groups {
        for f in files {
            let src = match std::fs::read(f) {
                Ok(b) => b,
                Err(e) => {
                    eprintln!("fmt-fixpoint: {}: unreadable: {e}", f.display());
                    bad += 1;
                    continue;
                }
            };
            let once = pass(&src);
            let twice = once.as_ref().map_err(String::clone).and_then(|o| pass(o));
            match (once, twice) {
                (Ok(a), Ok(b)) if a == b => {}
                (Ok(a), Ok(b)) => {
                    bad += 1;
                    let (la, lb) = (String::from_utf8_lossy(&a), String::from_utf8_lossy(&b));
                    let at = la
                        .lines()
                        .zip(lb.lines())
                        .position(|(x, y)| x != y)
                        .unwrap_or_else(|| la.lines().count().min(lb.lines().count()));
                    eprintln!(
                        "fmt-fixpoint: {} ({group}) is not a fixed point: the second pass \
                         changes line {} of the first's output",
                        f.display(),
                        at + 1
                    );
                    eprintln!(
                        "  first:  {}",
                        la.lines().nth(at).unwrap_or("<end of file>")
                    );
                    eprintln!(
                        "  second: {}",
                        lb.lines().nth(at).unwrap_or("<end of file>")
                    );
                }
                (Err(e), _) | (_, Err(e)) => {
                    bad += 1;
                    eprintln!("fmt-fixpoint: {}: {e}", f.display());
                }
            }
        }
    }
    let total = corpus_files.len() + std_files.len() + regressions.len() + extra.len();
    if bad == 0 {
        eprintln!(
            "fmt-fixpoint: {total} file(s) formatted twice — {} corpus, {} std (wolf-std {}), \
             {} fmt regressions, {} named — every one a fixed point",
            corpus_files.len(),
            std_files.len(),
            &pin[..pin.len().min(10)],
            regressions.len(),
            extra.len()
        );
        ExitCode::SUCCESS
    } else {
        eprintln!(
            "fmt-fixpoint: {bad} of {total} file(s) not a fixed point: `wolf fmt` must reach its \
             layout in one pass ([gram.fmt.canon]) — reduce the construct the lines above \
             name and fix the formatter, never the file"
        );
        ExitCode::FAILURE
    }
}

// --------------------------------------------------------- audit-surface --

/// The unsafety-inventory gate (I13 precursor). Runs `wolf
/// audit-surface` through the driver (xtask stays independent of
/// compiler crates): the corpus's trusted litmus and the green fixture
/// must audit clean; the undeclared-trusted fixture must FAIL — the
/// ring-2 manifest rule (E1303) is a build error, red-tested here.
fn audit_surface() -> ExitCode {
    if !run_ok("cargo", &["build", "-p", "wolf_driver", "--quiet"]) {
        eprintln!("audit-surface: failed to build wolf");
        return ExitCode::FAILURE;
    }
    let wolf = match xtask::wolf_bin::require("audit-surface") {
        Ok(w) => w,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::FAILURE;
        }
    };
    // Green: the corpus memory package (its wolf.pkg declares `root`)
    // and the declared fixture.
    for target in ["corpus/memory/unsafe_trusted.lu", "xtask/fixtures/audit/ok"] {
        let out = Command::new(&wolf)
            .args(["audit-surface", target])
            .output()
            .expect("run wolf audit-surface");
        if !out.status.success() {
            eprintln!(
                "audit-surface: `{target}` should audit clean but failed:\n{}",
                String::from_utf8_lossy(&out.stderr)
            );
            return ExitCode::FAILURE;
        }
        let stdout = String::from_utf8_lossy(&out.stdout);
        if !stdout.contains("trusted fn") {
            eprintln!(
                "audit-surface: `{target}` inventory is missing its trusted roster:\n{stdout}"
            );
            return ExitCode::FAILURE;
        }
        eprint!("{stdout}");
    }
    // Red: an undeclared trusted module fails the build (E1303).
    let out = Command::new(&wolf)
        .args(["audit-surface", "xtask/fixtures/audit/undeclared"])
        .output()
        .expect("run wolf audit-surface");
    if out.status.success() {
        eprintln!(
            "audit-surface: the undeclared-trusted fixture must FAIL — E1303 is load-bearing"
        );
        return ExitCode::FAILURE;
    }
    if !String::from_utf8_lossy(&out.stderr).contains("E1303") {
        eprintln!("audit-surface: the red fixture failed without citing E1303");
        return ExitCode::FAILURE;
    }
    eprintln!("audit-surface: inventory green; undeclared-trusted red-test holds");
    ExitCode::SUCCESS
}

// ------------------------------------------------------------ print-gate --

/// Compiler-phase crates never print: all reporting flows through
/// wolf_diag's structured values and the driver's reporters. wolf_diag
/// itself is exempt (renderers live there but return strings; the gate
/// keeps phases honest, not the engine).
fn print_gate() -> ExitCode {
    let gated = [
        "wolf_lex",
        "wolf_parse",
        "wolf_ast",
        "wolf_sema",
        "wolf_mem",
        "wolf_wir",
    ];
    let mut bad = 0u32;
    for krate in gated {
        let src = Path::new("crates").join(krate).join("src");
        let mut files = Vec::new();
        collect_rs_files(&src, &mut files);
        for f in files {
            let body = std::fs::read_to_string(&f).unwrap_or_default();
            for (i, line) in body.lines().enumerate() {
                let t = line.trim_start();
                if t.starts_with("//") {
                    continue;
                }
                if t.contains("println!") || t.contains("eprintln!") || t.contains("print!") {
                    eprintln!(
                        "print-gate: {}:{}: compiler phases do not print — emit a Diagnostic",
                        f.display(),
                        i + 1
                    );
                    bad += 1;
                }
            }
        }
    }
    // wolf-lang#358 (wolf-lang#39): the second half of the same discipline —
    // what the phases DO say carries no schedule vocabulary. The
    // conservatism ledger's refusal names and the diagnostics beside
    // them are read by people who have never heard of a sprint, and
    // for years they closed with `(c06)` / `(dae8ea0 std sync)` /
    // `deferred from …`. The registry has its own gate for
    // `--explain` prose; this one covers every other string a phase
    // hands a reader. Spec clause anchors (`[mem.ub.defined]`) and
    // D-numbered decisions are public vocabulary and stay.
    for krate in gated
        .iter()
        .chain(["wolf_driver", "wolf_pkg", "wolf_query"].iter())
    {
        let src = Path::new("crates").join(krate).join("src");
        let mut files = Vec::new();
        collect_rs_files(&src, &mut files);
        for f in files {
            let body = std::fs::read_to_string(&f).unwrap_or_default();
            for (i, line) in body.lines().enumerate() {
                let t = line.trim_start();
                if t.starts_with("//") {
                    continue;
                }
                for lit in string_literals(line) {
                    // Prose, not a name: a reader-facing message is a
                    // sentence. `"c00"` is a cluster's object name and
                    // a sprint id a panic key; neither is what this gate
                    // is about.
                    if !lit.contains(' ') {
                        continue;
                    }
                    if let Some(id) = schedule_id(&lit) {
                        eprintln!(
                            "print-gate: {}:{}: reader-facing string names `{id}` — \
                             a sprint or campaign id is not the reader's vocabulary",
                            f.display(),
                            i + 1
                        );
                        bad += 1;
                    }
                }
            }
        }
    }
    if bad > 0 {
        ExitCode::FAILURE
    } else {
        eprintln!("print-gate: compiler phases are print-free and schedule-free");
        ExitCode::SUCCESS
    }
}

/// Every double-quoted literal on one source line, roughly: enough to
/// tell a message from the code around it, without a Rust parser.
fn string_literals(line: &str) -> Vec<String> {
    let b = line.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'"' {
            // A raw string's delimiter is not a message we can read
            // by this rule; skip the line's remainder.
            let mut j = i + 1;
            let mut lit = String::new();
            while j < b.len() {
                if b[j] == b'\\' {
                    j += 2;
                    continue;
                }
                if b[j] == b'"' {
                    break;
                }
                lit.push(b[j] as char);
                j += 1;
            }
            out.push(lit);
            i = j + 1;
        } else {
            i += 1;
        }
    }
    out
}

/// A schedule identifier standing alone in reader-facing prose:
/// `sNN`, `cNN`, `isNN`, `XN`. The marker is a lowercase `s`/`c`, the
/// pair `is`, or an uppercase `X`, followed by digits and closed by a
/// non-word byte. Paths and identifiers are excluded by the boundary
/// test; the caller only offers literals that read as sentences, so a
/// bare name like a cluster's `c00` never reaches here.
fn schedule_id(text: &str) -> Option<String> {
    let b = text.as_bytes();
    for i in 0..b.len() {
        let mark = if b[i..].starts_with(b"is") {
            2
        } else if b[i] == b's' || b[i] == b'c' || b[i] == b'X' {
            1
        } else {
            continue;
        };
        let digits = &b[i + mark..];
        let boundary_ok = i == 0 || !(b[i - 1].is_ascii_alphanumeric() || b[i - 1] == b'_');
        let n = digits.iter().take_while(|d| d.is_ascii_digit()).count();
        if !boundary_ok || n == 0 {
            continue;
        }
        // `X` ids are one digit; `s`/`c`/`is` ids are two or three.
        let want = if b[i] == b'X' { 1..=1 } else { 2..=3 };
        if !want.contains(&n) {
            continue;
        }
        let after = digits.get(n);
        if after.is_some_and(|c| c.is_ascii_alphanumeric() || *c == b'_') {
            continue;
        }
        return Some(text[i..i + mark + n].to_string());
    }
    None
}

fn collect_rs_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let p = entry.path();
        if p.is_dir() {
            collect_rs_files(&p, out);
        } else if p.extension().is_some_and(|e| e == "rs") {
            out.push(p);
        }
    }
}

// ----------------------------------------------------------- conformance --

/// Tag validity + coverage report ([conf.tag], [conf.cover]). Gates on
/// validity; coverage is informational (the debt list).
fn conformance_cmd(args: &[String]) -> ExitCode {
    let out_path = args
        .iter()
        .find_map(|a| a.strip_prefix("--out="))
        .map(PathBuf::from);
    let anchors: serde_json::Value = match std::fs::read_to_string("spec/anchors.json") {
        Ok(s) => serde_json::from_str(&s).expect("anchors.json parses"),
        Err(e) => {
            eprintln!("conformance: read spec/anchors.json: {e} (run spec-extract)");
            return ExitCode::FAILURE;
        }
    };
    let registry = anchors["anchors"].as_object().expect("anchors map");
    let mut files = Vec::new();
    collect_wolf_files(Path::new("corpus"), &mut files);
    files.sort();
    let mut bad = 0u32;
    let mut forward = 0u32;
    let mut untagged = Vec::new();
    let mut tests_per_clause: BTreeMap<String, u32> = BTreeMap::new();
    for f in &files {
        let src = std::fs::read_to_string(f).expect("read corpus file");
        let d = match corpus::parse_directives(&src) {
            Ok(d) => d,
            Err(_) => continue, // xtask corpus owns directive errors
        };
        let litmus = ["grammar", "memory", "conc"]
            .iter()
            .any(|t| f.starts_with(Path::new("corpus").join(t)));
        if d.conforms.is_empty() {
            if litmus {
                eprintln!(
                    "conformance: {}: litmus file missing `conforms:`",
                    f.display()
                );
                bad += 1;
            } else {
                untagged.push(f.clone());
            }
            continue;
        }
        for tag in &d.conforms {
            let ns = tag.split('.').next().unwrap_or("");
            if xtask::spec::is_registered_ns(ns) {
                if registry.contains_key(tag) {
                    *tests_per_clause.entry(tag.clone()).or_default() += 1;
                } else {
                    eprintln!(
                        "conformance: {}: unknown anchor `{tag}` (not in anchors.json)",
                        f.display()
                    );
                    bad += 1;
                }
            } else if xtask::spec::FORWARD_NS.contains(&ns) {
                forward += 1;
            } else {
                eprintln!(
                    "conformance: {}: tag `{tag}` in unregistered namespace `{ns}`",
                    f.display()
                );
                bad += 1;
            }
        }
    }
    let covered = tests_per_clause.len();
    let total = registry.len();
    eprintln!(
        "conformance: {} anchors, {} covered ({} debt), {} forward tags, {} untagged non-litmus files",
        total,
        covered,
        total - covered,
        forward,
        untagged.len()
    );
    if let Some(out) = out_path {
        let commit = git_short_sha();
        let mut body = String::new();
        for (clause, owner) in registry {
            let tests = tests_per_clause.get(clause.as_str()).copied().unwrap_or(0);
            let status = if tests > 0 { "covered" } else { "debt" };
            let _ = owner;
            body.push_str(
                &serde_json::json!({
                    "clause": clause, "tests": tests, "status": status, "commit": commit,
                    "style": style_version(),
                })
                .to_string(),
            );
            body.push('\n');
        }
        if let Some(parent) = out.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent).expect("mkdir conformance out dir");
        }
        std::fs::write(&out, body).expect("write conformance report");
        eprintln!("conformance: report -> {}", out.display());
    }
    if bad > 0 {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}

// ---------------------------------------------------------------- differ --

/// Reference differential harness ([proto.harness.differ]).
///
/// Flags: `--self` diffs wolfgang against itself (the CI protocol
/// self-check). `--checked` drives impl A (wolfgang) through the
/// miri-lite so the `run` rung is reached — the checker-vs-oracle
/// differential of the checker's design; without it wolfgang reports
/// `unsupported` past `mem` and only the static rungs compare.
/// `--corpus=<dir>` walks an alternate corpus root (e.g. the pinned
/// interpreter's vendored tree, so both sides see files their pins
/// share).
/// The `[conf.trap.map]` correspondence: the dynamic trap kind a
/// static memory-tier rejection code maps to. When wolfgang rejects a
/// file with `fail(CODE)` and the oracle traps with the paired kind,
/// the two implementations *agree* — the static tier caught at compile
/// time exactly the fault the dynamic tier would raise (the
/// static-vs-dynamic soundness relationship, consistent). A `None`
/// entry means the code has no dynamic counterpart in the closed
/// trap vocabulary (E1006 is a compile error by construction —
/// `[mem.ub.defined]`), so an oracle that runs it clean is a
/// completeness note, never a divergence.
fn static_code_to_trap(code: &str) -> Option<&'static str> {
    match code {
        "E1001" => Some("use-after-move"),
        // E1013 (`26fa98e`, [mem.iter.excl]): one rule, two enforcement
        // modes — wolfgang rejects the mutated-while-iterated shape
        // statically, lupin traps it. The lupin mirror lands in
        // v0.1.8; until that pin, an oracle running the shape clean
        // is the expected conservatism note, not a divergence. E1014
        // E1014 (callee-side read-mode) mirrors as exclusivity,
        // pinned by the v0.1.8 write barrier.
        "E1002" | "E1013" | "E1014" => Some("exclusivity"),
        "E1004" | "E1005" | "E1010" | "E1011" | "E1012" => Some("region-fault"),
        // The conc family (spec 03): E1101's shape is the data race
        // an oracle's detector reports ([conc.mm.race.3]); E1103's is
        // the self-acquisition deadlock ([conc.deadlock.self]). E1102
        // has no dynamic counterpart — capture-by-copy machines run
        // the unsendable-payload shape with task-local effects, so an
        // oracle that runs it clean is a completeness note.
        "E1101" => Some("race"),
        "E1103" => Some("deadlock"),
        _ => None,
    }
}

/// One pass of the differential: impl A against ONE impl B over the
/// whole corpus. The measured pass emits its ledger to stdout as it
/// goes; a `--control` pass (#281) runs silent and hands the ledger
/// back so the two can be diffed.
struct DifferPass {
    agreements: u32,
    completeness: u32,
    soundness: u32,
    unsupported: u32,
    forward_pins: u32,
    divergences: u32,
    entries: u32,
    a_run: u32,
    b_run: u32,
    both_run: u32,
    /// file -> the ledger class(es) this pass filed it under. A file
    /// that never became an entry (a module member, a spawn failure) is
    /// absent. `unsupported` is a class here because the conservatism
    /// ledger is a ledger: a count that moves out of it moved.
    ledger: BTreeMap<String, Vec<String>>,
    /// file -> B's (verdict, stdout sha). The control diff reads this
    /// to find the moves that live BELOW every count: `compare` looks
    /// at stdout only when both records declare `seeded`, and no corpus
    /// file is seeded, so an interpreter that changed what it PRINTS
    /// moves nothing in the table. At r13 that is exactly where the
    /// real interpreter delta lived, and no count could see it (#281).
    b_side: BTreeMap<String, (String, String)>,
}

/// One control-diff row: the file, what the control filed it as, and
/// what this run filed it as (or, below the ledger, B's two verdicts,
/// or the two stdout shas it printed under one verdict).
type ControlMove = (String, String, String);

/// The control diff, pure (#281): which files changed ledger class
/// between the control pass and the measured one, and which moved only
/// below the ledger. Both directions of the first list matter — a bump
/// that OPENS a class is the finding the ritual exists to catch.
fn control_diff(
    control: &DifferPass,
    measured: &DifferPass,
) -> (Vec<ControlMove>, Vec<ControlMove>) {
    let render = |v: Option<&Vec<String>>| match v {
        None => "(not an entry)".to_string(),
        Some(v) if v.is_empty() => "agreement".to_string(),
        Some(v) => v.join("+"),
    };
    let mut files: BTreeSet<&String> = control.ledger.keys().collect();
    files.extend(measured.ledger.keys());
    let mut moved = Vec::new();
    for f in &files {
        let (c, m) = (control.ledger.get(*f), measured.ledger.get(*f));
        if c != m {
            moved.push(((*f).clone(), render(c), render(m)));
        }
    }
    let mut below = Vec::new();
    for (f, (cv, cs)) in &control.b_side {
        let Some((mv, ms)) = measured.b_side.get(f) else {
            continue;
        };
        // Only a file whose ledger class did NOT move: a class move is
        // already reported above, and its bytes moving with it is not a
        // second finding.
        if control.ledger.get(f) != measured.ledger.get(f) {
            continue;
        }
        // Two ways B can answer differently inside one class. Its VERDICT
        // moved (r15: a `fail`-pinned file sits in the completeness class
        // whatever B answers, so lupin going from running it to refusing
        // it by the pinned code reached no count and, until this arm, no
        // line either); or its verdict held and its printed bytes moved
        // (r13's `Closed` -> `closed`).
        if cv != mv {
            below.push((f.clone(), cv.clone(), mv.clone()));
        } else if cs != ms {
            let short = |h: &str| format!("stdout sha {}..", &h[..8.min(h.len())]);
            below.push((f.clone(), short(cs), short(ms)));
        }
    }
    (moved, below)
}

/// A control may be named as a binary OR as the release ARCHIVE the
/// previous stamp points at — CI's sibling step fetches an archive, so
/// the ritual accepts what CI fetches. Returns the command to run and
/// the temp dir to clean up afterwards.
fn control_binary(spec: &str) -> Result<(String, Option<PathBuf>), String> {
    let name = Path::new(spec)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or_default();
    if !(name.ends_with(".tar.gz") || name.ends_with(".tgz")) {
        return Ok((spec.to_string(), None));
    }
    let dir = std::env::temp_dir().join(format!("differ-control-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).map_err(|e| format!("mkdir {}: {e}", dir.display()))?;
    let unpacked = Command::new("tar")
        .args(["-xzf", spec, "-C"])
        .arg(&dir)
        .arg("--strip-components=1")
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    if !unpacked {
        let _ = std::fs::remove_dir_all(&dir);
        return Err(format!("could not unpack the control archive `{spec}`"));
    }
    let named = dir.join("lupin");
    let bin = if named.is_file() {
        named
    } else {
        std::fs::read_dir(&dir)
            .ok()
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.path())
            .find(|p| p.is_file() && p.extension().is_none())
            .ok_or_else(|| {
                format!(
                    "the control archive `{spec}` unpacks no `lupin` and no extensionless binary"
                )
            })?
    };
    Ok((bin.display().to_string(), Some(dir)))
}

#[allow(clippy::too_many_arguments)]
fn differ_pass(
    cmd_a: &str,
    cmd_b: &str,
    files: &[PathBuf],
    triage: bool,
    checked: bool,
    native: bool,
    emit: bool,
) -> DifferPass {
    // Impl A (wolfgang) reaches the run rung under `--checked`; the flag
    // is carried via the environment so wolf-interp — which ignores
    // WOLF_CHECKED — is untouched, keeping the two implementations
    // independent (no shared code).
    let conform_run = |cmd: &str, file: &Path, is_a: bool| -> Result<serde_json::Value, String> {
        let parts: Vec<&str> = cmd.split_whitespace().collect();
        let mut command = Command::new(parts[0]);
        command
            .args(&parts[1..])
            .args(["conform-run"])
            .arg(file)
            .arg("--json");
        if is_a && checked {
            command.env("WOLF_CHECKED", "1");
        }
        if is_a && native {
            command.env("WOLF_NATIVE", "1");
        }
        let out = command.output().map_err(|e| format!("spawn {cmd}: {e}"))?;
        if !out.status.success() {
            return Err(format!("{cmd}: conform-run exited nonzero"));
        }
        serde_json::from_slice(&out.stdout).map_err(|e| format!("{cmd}: bad record: {e}"))
    };
    let mut p = DifferPass {
        agreements: 0,
        completeness: 0,
        soundness: 0,
        unsupported: 0,
        forward_pins: 0,
        divergences: 0,
        entries: 0,
        a_run: 0,
        b_run: 0,
        both_run: 0,
        ledger: BTreeMap::new(),
        b_side: BTreeMap::new(),
    };
    for f in files {
        let key = f.display().to_string();
        let directives = std::fs::read_to_string(f)
            .ok()
            .and_then(|src| corpus::parse_directives(&src).ok());
        if directives.as_ref().is_some_and(|d| d.is_member()) {
            continue; // compiled through its module's entry file
        }
        // A forward pin (`04daf40`) enters the conservatism ledger honestly —
        // A declines a construct it has not implemented — but it is not
        // the same fact as a rule one side enforces and the other does
        // not, so the ledger publishes it as its own number.
        let forward = directives.is_some_and(|d| d.forward.is_some());
        let (ra, rb) = match (conform_run(cmd_a, f, true), conform_run(cmd_b, f, false)) {
            (Ok(a), Ok(b)) => (a, b),
            (Err(e), _) | (_, Err(e)) => {
                eprintln!("differ: {}: {e}", f.display());
                p.divergences += 1;
                continue;
            }
        };
        let mut classes: Vec<String> = Vec::new();
        for (name, r) in [("A", &ra), ("B", &rb)] {
            if let Err(e) = xtask::protocol::validate_record(r) {
                eprintln!("differ: {}: impl {name} record invalid: {e}", f.display());
                p.divergences += 1;
                classes.push(format!("invalid-{name}"));
            }
        }
        p.entries += 1;
        p.b_side.insert(
            key.clone(),
            (
                rb["verdict"].as_str().unwrap_or_default().to_string(),
                rb["stdout_sha256"].as_str().unwrap_or_default().to_string(),
            ),
        );
        let (ca, cb) = (
            xtask::protocol::covered_at_run(&ra),
            xtask::protocol::covered_at_run(&rb),
        );
        p.a_run += u32::from(ca);
        p.b_run += u32::from(cb);
        p.both_run += u32::from(ca && cb);
        let structural =
            !ra["seeded"].as_bool().unwrap_or(false) || !rb["seeded"].as_bool().unwrap_or(false);
        if ra["verdict"] == serde_json::json!("unsupported")
            || rb["verdict"] == serde_json::json!("unsupported")
        {
            p.unsupported += 1;
            p.forward_pins += u32::from(forward);
            classes.push("unsupported".into());
        }
        let va = ra["verdict"].as_str().unwrap_or("");
        let vb = rb["verdict"].as_str().unwrap_or("");
        // Triage of the fail-vs-run pair: wolfgang (A) rejected
        // statically, the oracle (B) ran to a dynamic outcome.
        if triage && let Some(code) = va.strip_prefix("fail(").and_then(|s| s.strip_suffix(')')) {
            // Agreement: the static code maps to the oracle's trap.
            if let Some(k) = static_code_to_trap(code)
                && vb == format!("trap({k})")
            {
                p.agreements += 1;
                classes.push("agreement".into());
                p.ledger.insert(key, classes);
                continue;
            }
            // Completeness note: static stricter, oracle runs clean
            // or the code has no dynamic counterpart. Logged, not a
            // divergence (the backlog that feeds rule refinement).
            if emit {
                println!(
                    "{}",
                    serde_json::json!({
                        "file": key,
                        "class": "Completeness",
                        "a": va,
                        "b": vb,
                    })
                );
            }
            p.completeness += 1;
            classes.push("Completeness".into());
            p.ledger.insert(key, classes);
            continue;
        }
        // Soundness direction: A accepted (ran) but B faulted/UB'd.
        if triage
            && (va.starts_with("exit(") || va == "pass")
            && (vb.starts_with("trap(") || vb.starts_with("ub("))
        {
            if emit {
                println!(
                    "{}",
                    serde_json::json!({
                        "file": key,
                        "class": "SOUNDNESS",
                        "a": va,
                        "b": vb,
                    })
                );
            }
            p.soundness += 1;
            p.divergences += 1;
            classes.push("SOUNDNESS".into());
            p.ledger.insert(key, classes);
            continue;
        }
        if let Some((class, detail)) = xtask::protocol::compare(&ra, &rb, structural) {
            if emit {
                println!(
                    "{}",
                    serde_json::json!({
                        "file": key,
                        "class": format!("{class:?}"),
                        "detail": detail,
                    })
                );
            }
            p.divergences += 1;
            classes.push(format!("{class:?}"));
        } else if va == vb
            && (va.starts_with("exit(") || va.starts_with("trap(") || va.starts_with("ub("))
        {
            p.agreements += 1;
            classes.push("agreement".into());
        }
        p.ledger.insert(key, classes);
    }
    p
}

fn differ_cmd(args: &[String]) -> ExitCode {
    // Triage: cross-implementation runs classify a wolfgang
    // `fail(CODE)` against the oracle's dynamic outcome by the
    // static-vs-dynamic contract, instead of calling every such pair
    // a raw verdict divergence (which is what `--self` needs but a
    // cross-impl run does not). Soundness-direction findings
    // (wolfgang-accepts + oracle-faults) stay hard failures; everything
    // static-stricter is a logged completeness note.
    //
    // `--control <prev>` (#281) is the re-stamp ritual's control arm:
    // the SAME corpus and the SAME impl A, run a second time against
    // the interpreter the previous stamp named, so that "what the
    // interpreter bump moved" is measured instead of assumed. r13 ran
    // it by hand and found the answer was NONE of the seven counts
    // that had moved; without the control all seven would have been
    // credited to the interpreter.
    let mut control_spec: Option<String> = None;
    let mut rest: Vec<String> = Vec::new();
    let mut it = args.iter();
    while let Some(a) = it.next() {
        if let Some(v) = a.strip_prefix("--control=") {
            control_spec = Some(v.to_string());
        } else if a == "--control" {
            let Some(v) = it.next() else {
                eprintln!("differ: --control needs a path (a lupin binary or a .tar.gz archive)");
                return ExitCode::from(2);
            };
            control_spec = Some(v.clone());
        } else {
            rest.push(a.clone());
        }
    }
    let args = &rest[..];
    let triage = args.iter().any(|a| a == "--triage");
    let checked = args.iter().any(|a| a == "--checked");
    // `--native`: impl A compiles each file to MACHINE CODE and
    // reports the executed binary's verdict — the first
    // compiled-vs-interpreted differential. Carried by environment for
    // the same reason as `--checked`.
    let native = args.iter().any(|a| a == "--native");
    let corpus_root = args
        .iter()
        .find_map(|a| a.strip_prefix("--corpus="))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("corpus"));
    let (cmd_a, cmd_b): (String, String) = if args.iter().any(|a| a == "--self") {
        if !run_ok("cargo", &["build", "-p", "wolf_driver", "--quiet"]) {
            eprintln!("differ: failed to build wolf");
            return ExitCode::FAILURE;
        }
        let w = xtask::wolf_bin::wolf_exe().display().to_string();
        (w.clone(), w)
    } else {
        let free: Vec<&String> = args.iter().filter(|a| !a.starts_with("--")).collect();
        let [a, b] = free.as_slice() else {
            eprintln!(
                "differ: need <implA-cmd> <implB-cmd> (or --self) [--checked] [--native] [--corpus=DIR] [--control PREV]"
            );
            return ExitCode::from(2);
        };
        ((*a).clone(), (*b).clone())
    };
    let mut files = Vec::new();
    collect_wolf_files(&corpus_root, &mut files);
    files.sort();
    let p = differ_pass(&cmd_a, &cmd_b, &files, triage, checked, native, true);
    if triage {
        eprintln!(
            "differ: {} file(s) — {} agreement(s), {} completeness note(s), {} SOUNDNESS finding(s), {} unsupported ({} forward pin(s)); {} hard divergence(s)",
            files.len(),
            p.agreements,
            p.completeness,
            p.soundness,
            p.unsupported,
            p.forward_pins,
            p.divergences,
        );
    } else {
        eprintln!(
            "differ: {} file(s), {} divergence(s), {} in conservatism ledger \
             (unsupported), {} of them forward pin(s)",
            files.len(),
            p.divergences,
            p.unsupported,
            p.forward_pins,
        );
    }
    eprintln!(
        "differ: run-rung coverage — A executed {}, B executed {}, \
         BOTH executed {} of {} entries ([proto.cmp.coverage]; \
         `cargo xtask lane-coverage` is the gated union across A's lanes)",
        p.a_run, p.b_run, p.both_run, p.entries
    );
    // ------------------------------------------------- the control --
    if let Some(spec) = control_spec {
        let (cmd_c, tmp) = match control_binary(&spec) {
            Ok(v) => v,
            Err(e) => {
                eprintln!("differ: control REFUSED — {e}");
                return ExitCode::FAILURE;
            }
        };
        let ident = Command::new(&cmd_c)
            .arg("--version")
            .output()
            .ok()
            .and_then(|o| {
                String::from_utf8_lossy(&o.stdout)
                    .lines()
                    .next()
                    .map(str::to_string)
            })
            .unwrap_or_else(|| "(no --version line)".into());
        eprintln!(
            "differ: control — the same {} file(s), the same impl A, against the PREVIOUS interpreter: {ident}",
            files.len()
        );
        let c = differ_pass(&cmd_a, &cmd_c, &files, triage, checked, native, false);
        if let Some(dir) = tmp {
            let _ = std::fs::remove_dir_all(dir);
        }
        eprintln!(
            "differ: control ledger — {} agreement(s), {} completeness note(s), {} SOUNDNESS finding(s), {} unsupported ({} forward pin(s)); {} hard divergence(s)",
            c.agreements, c.completeness, c.soundness, c.unsupported, c.forward_pins, c.divergences,
        );
        eprintln!(
            "differ: control coverage — A executed {}, B executed {}, BOTH executed {} of {} entries",
            c.a_run, c.b_run, c.both_run, c.entries
        );
        let cells: [(&str, i64, i64); 8] = [
            ("agreements", c.agreements.into(), p.agreements.into()),
            ("completeness", c.completeness.into(), p.completeness.into()),
            ("soundness", c.soundness.into(), p.soundness.into()),
            ("unsupported", c.unsupported.into(), p.unsupported.into()),
            ("hard", c.divergences.into(), p.divergences.into()),
            ("coverage A", c.a_run.into(), p.a_run.into()),
            ("coverage B", c.b_run.into(), p.b_run.into()),
            ("coverage BOTH", c.both_run.into(), p.both_run.into()),
        ];
        for (name, was, now) in cells {
            if was != now {
                eprintln!(
                    "differ: control  {name:<14} {was} -> {now} ({:+})",
                    now - was
                );
            }
        }
        let (moved, below) = control_diff(&c, &p);
        eprintln!(
            "differ: THE INTERPRETER BUMP MOVED {} LEDGER COUNT(S).",
            moved.len()
        );
        for (f, was, now) in &moved {
            eprintln!("differ: control  {f}  {was} -> {now}");
        }
        eprintln!(
            "differ: control — {} file(s) moved BELOW the ledger (B's verdict or printed \
             bytes changed while its class did not: a `fail`-pinned file is a completeness \
             note whatever B answers, and `compare` reads stdout only on a seeded pair, so \
             these reach NO count and are invisible to the table above)",
            below.len()
        );
        for (f, was, now) in &below {
            eprintln!("differ: control  {f}  B {was} -> {now}");
        }
    }
    if p.divergences > 0 {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}

// ------------------------------------------------------------------ dist --

/// Release-artifact mechanics (first a stub): build the host-target `wolf`
/// binary and stage a versioned archive under target/dist/. The release
/// workflow runs this per-OS on the tier-1 matrix; c13 fills in substance
/// (real cross-compilation, signing).
/// The build stamp, computed by the BUILDER (build scripts are banned,
/// so the probe lupin keeps in build.rs lives here): `WOLF_COMMIT` is
/// HEAD's short sha, and `WOLF_RELEASE=v{version}` rides along only when
/// that exact release tag points at HEAD. `wolf --version` and the
/// observation record's `impl_version` read both at compile time — a
/// build made any other way (plain `cargo build`, a tarball) is
/// unstamped and prints `+dev.unknown`: unverifiable is dev.
fn version_stamp() -> Vec<(&'static str, String)> {
    let commit = git_short_sha();
    let mut stamp = Vec::new();
    if commit != "unknown" {
        stamp.push(("WOLF_COMMIT", commit));
    }
    if let Some(tag) = release_stamp(&git_tags_at_head(), env!("CARGO_PKG_VERSION")) {
        stamp.push(("WOLF_RELEASE", tag));
    }
    stamp
}

/// The release decision, pure: the stamp is granted only when the tag
/// list at HEAD contains exactly `v{version}` — this workspace's own
/// release tag, no other spelling.
fn release_stamp(tags_at_head: &[String], version: &str) -> Option<String> {
    let tag = format!("v{version}");
    tags_at_head.contains(&tag).then_some(tag)
}

fn git_tags_at_head() -> Vec<String> {
    Command::new("git")
        .args(["tag", "--points-at", "HEAD"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| {
            String::from_utf8_lossy(&o.stdout)
                .lines()
                .map(|l| l.trim().to_string())
                .filter(|l| !l.is_empty())
                .collect()
        })
        .unwrap_or_default()
}

// --------------------------------------------------- release-notes --

/// The CHANGELOG entry for a release tag (#214).
///
/// `GET /repos/wolffe-lang/wolf-lang/releases/tags/v0.2.2` answered with
/// a `body` of length 0, and so did v0.2.1: `release.yml` created the
/// release with `--title` and nothing else, so the paragraph written for
/// a newcomer lived only in `CHANGELOG.md` and a learner arriving from a
/// download link never read it. The release job passes this text to
/// `gh release create --notes-file`, so the body fills itself at the
/// tag instead of needing a hand step nobody remembers.
///
/// The section runs from `## <version>` to the next top-level `## `.
/// Fenced blocks are transparent, which is not a nicety: the 0.2.2 entry
/// quotes a compiler refusal inside a fence, and a heading that appears
/// in one is content, not the next release. Everything else is carried
/// through verbatim — the `###` subsections, and the repo-relative
/// `[docs/platforms.md](docs/platforms.md)` link, which a GitHub release
/// page is the one place that resolves correctly.
fn release_notes(changelog: &str, tag: &str) -> Result<String, String> {
    // A pre-release tag (`v0.2.16-rc.1`, r21's #226 rehearsal) carries the
    // entry of the release it rehearses: the rc exists to prove the
    // release page's mechanics on the real notes, and a `## 0.2.16-rc.1`
    // heading would be a second entry nobody curates.
    let version = tag.strip_prefix('v').unwrap_or(tag);
    let version = version.split_once('-').map_or(version, |(v, _)| v);
    let mut body: Vec<&str> = Vec::new();
    let mut collecting = false;
    let mut fenced = false;
    for line in changelog.lines() {
        if line.starts_with("```") {
            fenced = !fenced;
        } else if !fenced && line.starts_with("## ") {
            if collecting {
                break; // the next release's heading ends this one
            }
            // `## 0.2.2 — 2026-09-02`, or a bare `## 0.2.2`. A longer
            // version that merely starts the same (`0.2.30`) is not it.
            collecting = line[3..]
                .trim_start()
                .strip_prefix(version)
                .is_some_and(|rest| rest.is_empty() || rest.starts_with(char::is_whitespace));
            continue; // the heading is the release title, not its body
        }
        if collecting {
            body.push(line);
        }
    }
    if !collecting {
        return Err(format!(
            "CHANGELOG.md has no `## {version}` entry, so {tag}'s release body would be \
             empty — which is the whole of #214. Curate the entry before tagging."
        ));
    }
    let text = body.join("\n").trim().to_string();
    if text.is_empty() {
        return Err(format!("CHANGELOG.md's `## {version}` entry is empty"));
    }
    Ok(text)
}

/// `cargo xtask release-notes <TAG> [--out FILE]` — #214's mechanism,
/// as a command so the workflow stays a thin wrapper (and so the
/// extraction is testable without a tag).
fn release_notes_cmd(args: &[String]) -> ExitCode {
    let mut tag: Option<String> = None;
    let mut out: Option<String> = None;
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--out" => match it.next() {
                Some(path) => out = Some(path.clone()),
                None => {
                    eprintln!("release-notes: --out needs a path");
                    return ExitCode::from(2);
                }
            },
            other if other.starts_with("--") => {
                eprintln!("release-notes: unknown flag {other}");
                return ExitCode::from(2);
            }
            other => tag = Some(other.to_string()),
        }
    }
    let Some(tag) = tag else {
        eprintln!("release-notes: need a tag — `cargo xtask release-notes v0.2.3 [--out FILE]`");
        return ExitCode::from(2);
    };
    let changelog = match std::fs::read_to_string("CHANGELOG.md") {
        Ok(c) => c,
        Err(e) => {
            eprintln!("release-notes: cannot read CHANGELOG.md: {e}");
            return ExitCode::FAILURE;
        }
    };
    let notes = match release_notes(&changelog, &tag) {
        Ok(n) => n,
        Err(e) => {
            eprintln!("release-notes: {e}");
            return ExitCode::FAILURE;
        }
    };
    match out {
        Some(path) => {
            let parent = Path::new(&path)
                .parent()
                .filter(|p| !p.as_os_str().is_empty());
            if let Some(parent) = parent
                && let Err(e) = std::fs::create_dir_all(parent)
            {
                eprintln!("release-notes: cannot create {}: {e}", parent.display());
                return ExitCode::FAILURE;
            }
            if let Err(e) = std::fs::write(&path, format!("{notes}\n")) {
                eprintln!("release-notes: cannot write {path}: {e}");
                return ExitCode::FAILURE;
            }
            eprintln!(
                "release-notes: {tag} -> {path} ({} bytes, first line: {:?})",
                notes.len() + 1,
                notes.lines().next().unwrap_or_default()
            );
        }
        None => println!("{notes}"),
    }
    ExitCode::SUCCESS
}

/// Prior `target/dist` artifacts for THIS target (#212), as a pure
/// predicate over a directory listing.
///
/// `xtask dist` runs in every gauntlet, and the archive, the staged
/// tree and the smoke tree it writes are all named for the VERSION — so
/// a version bump renamed them and left the previous set behind
/// forever. r05 measured the cost: five runs' worth plus the fuzz
/// target dir took the release rig to 0 bytes free mid-release, which
/// deadlocks a tool harness that spools every output to a file first.
/// The second consequence is worse than disk: `release.yml` uploads
/// `target/dist/*.tar.gz` by GLOB, so an archive left over from an
/// older version would ride a tag it does not belong to.
///
/// One archive per target, never a history. `smoke` holds an unpacked
/// copy of exactly one archive, so it goes with them; another target's
/// artifacts are not this run's to delete (the release matrix builds
/// one host per job, and a cross-compiled tree will share the
/// directory when c13 lands).
fn stale_dist_entries(names: &[String], host: &str) -> Vec<String> {
    let suffix = format!("-{host}");
    let mut stale: Vec<String> = names
        .iter()
        .filter(|n| n.as_str() == "smoke" || (n.starts_with("wolf-") && n.contains(&suffix)))
        .cloned()
        .collect();
    stale.sort();
    stale
}

/// Remove what [`stale_dist_entries`] names, before anything is
/// written — including this version's own archive, which is about to be
/// rewritten and must never survive a failed build into the upload
/// glob. Each removal is named on stderr: a pruner that deletes
/// silently is one nobody can audit from a CI log.
fn prune_dist(dir: &Path, host: &str) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return; // no target/dist yet — nothing to prune
    };
    let names: Vec<String> = entries
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    for name in stale_dist_entries(&names, host) {
        let path = dir.join(&name);
        let removed = if path.is_dir() {
            std::fs::remove_dir_all(&path)
        } else {
            std::fs::remove_file(&path)
        };
        match removed {
            Ok(()) => eprintln!("dist: pruned prior {name}"),
            Err(e) => eprintln!("dist: could not prune {name}: {e}"),
        }
    }
}

// ------------------------------------------------------------- dist std --

/// Where `cargo xtask dist` reads the standard library's pin (
/// wolf-lang#415).
const STD_PIN_FILE: &str = "crates/wolf_driver/STD-PIN";
/// Where [`std_checkout`] keeps its fetched wolf-std checkouts, one per
/// pin. Outside `target/` (wolf-lang#769): see [`std_checkout`].
const STD_CHECKOUT_ROOT: &str = ".dist-std";

/// The repository the pinned commit is fetched from.
const STD_REPO_URL: &str = "https://github.com/wolffe-lang/wolf-std.git";

/// The file inside the archive's `std/` that records the commit it was
/// staged from: one 40-hex line, the shape boreutils' fetch-toolchain
/// writes for the std tree it stages (`git rev-parse FETCH_HEAD`).
const STD_REV_FILE: &str = "STD-REV";

/// The wolf-std commit a STD-PIN text names, as a pure parse: the one
/// `wolf-std-commit = <40 lowercase hex>` line, `#` lines ignored. A
/// short or uppercase sha, a second key line, or none at all is an
/// error — a pin that could name two commits is not a pin.
fn parse_std_pin(text: &str) -> Result<String, String> {
    let mut found = None;
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some(v) = line.strip_prefix("wolf-std-commit") else {
            return Err(format!("unexpected line in {STD_PIN_FILE}: {line}"));
        };
        let Some(v) = v.trim_start().strip_prefix('=') else {
            return Err(format!("unexpected line in {STD_PIN_FILE}: {line}"));
        };
        let v = v.trim();
        if v.len() != 40
            || !v
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            return Err(format!(
                "{STD_PIN_FILE}: `{v}` is not a full 40-hex lowercase commit"
            ));
        }
        if found.replace(v.to_string()).is_some() {
            return Err(format!("{STD_PIN_FILE} names wolf-std-commit twice"));
        }
    }
    found.ok_or_else(|| format!("{STD_PIN_FILE} names no wolf-std-commit"))
}

/// `git -C <dir> rev-parse HEAD`, or `None` when it is not a checkout.
fn git_head_of(dir: &Path) -> Option<String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["rev-parse", "HEAD"])
        .output()
        .ok()
        .filter(|o| o.status.success())?;
    Some(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// A wolf-std checkout at exactly `pin`. `WOLF_DIST_STD_SRC` names one a
/// packager fetched itself (a Homebrew resource, an AUR source), and is
/// refused unless its HEAD is the pin. Otherwise the pin is fetched by
/// sha, shallow, into `.dist-std/<pin>/` and reused while its HEAD is
/// still the pin; any other directory there is a previous pin's and is
/// pruned by name.
///
/// Not under `target/` (wolf-lang#769): `Swatinem/rust-cache`'s post step walks
/// all of `target/` as cargo's, deletes every file outside a profile
/// directory, takes the checkout's `tests/` for a profile's and opens
/// `tests/target` and `tests/trybuild` unawaited, so on every cache miss
/// it printed two ENOENT error annotations on a green job and saved a
/// mutilated checkout no build could reuse. `cargo clean` leaves this
/// directory; it is a shallow fetch of one commit, safe to delete.
fn std_checkout(pin: &str) -> Result<PathBuf, String> {
    if let Some(src) = std::env::var_os("WOLF_DIST_STD_SRC").filter(|v| !v.is_empty()) {
        let src = PathBuf::from(src);
        return match git_head_of(&src) {
            Some(head) if head == pin => Ok(src),
            Some(head) => Err(format!(
                "WOLF_DIST_STD_SRC={} is at {head}, not the pinned {pin} ({STD_PIN_FILE})",
                src.display()
            )),
            None => Err(format!(
                "WOLF_DIST_STD_SRC={} is not a git checkout, so its commit cannot be \
                 checked against the pin {pin}",
                src.display()
            )),
        };
    }
    let cache_root = Path::new(STD_CHECKOUT_ROOT);
    if let Ok(entries) = std::fs::read_dir(cache_root) {
        for e in entries.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            if name != pin {
                match std::fs::remove_dir_all(e.path()) {
                    Ok(()) => eprintln!("dist: pruned prior std checkout {name}"),
                    Err(err) => eprintln!("dist: could not prune std checkout {name}: {err}"),
                }
            }
        }
    }
    let dir = cache_root.join(pin);
    if git_head_of(&dir).as_deref() == Some(pin) && dir.join("std").is_dir() {
        eprintln!("dist: wolf-std {pin} (cached at {})", dir.display());
        return Ok(dir);
    }
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).map_err(|e| format!("mkdir {}: {e}", dir.display()))?;
    let d = dir.to_string_lossy().into_owned();
    let steps: [&[&str]; 3] = [
        &["-C", &d, "init", "-q"],
        &["-C", &d, "fetch", "-q", "--depth", "1", STD_REPO_URL, pin],
        &[
            "-C",
            &d,
            "-c",
            "advice.detachedHead=false",
            "checkout",
            "-q",
            "FETCH_HEAD",
        ],
    ];
    for args in steps {
        if !run_ok("git", args) {
            return Err(format!(
                "cannot fetch wolf-std {pin} from {STD_REPO_URL} (`git {}` failed); \
                 WOLF_DIST_STD_SRC=<checkout at the pin> stages it offline",
                args[2..].join(" ")
            ));
        }
    }
    match git_head_of(&dir) {
        Some(head) if head == pin => {
            eprintln!("dist: wolf-std {pin} fetched from {STD_REPO_URL}");
            Ok(dir)
        }
        other => Err(format!(
            "the fetched wolf-std is at {other:?}, not the pinned {pin}"
        )),
    }
}

/// Copy a directory tree, files and directories only. Anything else (a
/// symlink, a socket) is refused by name: the archive's std must be the
/// bytes of the pinned tree, not wherever a link happened to point.
fn copy_tree(from: &Path, to: &Path) -> Result<usize, String> {
    std::fs::create_dir_all(to).map_err(|e| format!("mkdir {}: {e}", to.display()))?;
    let mut entries: Vec<_> = std::fs::read_dir(from)
        .map_err(|e| format!("read {}: {e}", from.display()))?
        .flatten()
        .collect();
    entries.sort_by_key(|e| e.file_name());
    let mut files = 0;
    for e in entries {
        let ty = e
            .file_type()
            .map_err(|err| format!("{}: {err}", e.path().display()))?;
        let dest = to.join(e.file_name());
        if ty.is_dir() {
            files += copy_tree(&e.path(), &dest)?;
        } else if ty.is_file() {
            std::fs::copy(e.path(), &dest)
                .map_err(|err| format!("copy {}: {err}", e.path().display()))?;
            files += 1;
        } else {
            return Err(format!(
                "{} is neither a file nor a directory",
                e.path().display()
            ));
        }
    }
    Ok(files)
}

/// Stage the pinned standard library as `<stage>/std/`: the
/// checkout's `std/` tree, its two license files, and `STD-REV`. The
/// driver's default std root is exactly this directory beside the binary.
fn stage_std(stage: &Path) -> Result<String, String> {
    let text = std::fs::read_to_string(STD_PIN_FILE)
        .map_err(|e| format!("cannot read {STD_PIN_FILE}: {e}"))?;
    let pin = parse_std_pin(&text)?;
    let src = std_checkout(&pin)?;
    let dest = stage.join("std");
    let files = copy_tree(&src.join("std"), &dest)?;
    for f in ["LICENSE", "LICENSE-EXCEPTION", STD_REV_FILE] {
        if dest.join(f).exists() {
            return Err(format!(
                "wolf-std {pin}'s std/ already has a `{f}`; staging would overwrite it"
            ));
        }
    }
    for f in ["LICENSE", "LICENSE-EXCEPTION"] {
        std::fs::copy(src.join(f), dest.join(f))
            .map_err(|e| format!("wolf-std {pin} has no {f}: {e}"))?;
    }
    std::fs::write(dest.join(STD_REV_FILE), format!("{pin}\n"))
        .map_err(|e| format!("write {STD_REV_FILE}: {e}"))?;
    eprintln!("dist: staged std/ ({files} files) from wolf-std {pin}");
    Ok(pin)
}

/// The std smoke (wolf-lang#647): witness programs run by the UNPACKED `wolf` with
/// `WOLF_STD` removed and no `--std-root` and no `wolf.pkg` — the default
/// root beside the binary is the only std they can reach. The checked tier
/// answers on every host; the native tier must print the same or refuse by
/// name (exit 2) where it is unserved. Two witnesses: `use std.env`, which
/// any bundled std answers, and `use std.time`'s deadline helpers, which a
/// std older than wolffe-lang/wolf-std#170 does not have — so a STD-PIN that
/// moves backwards past them is red here by name.
fn smoke_std(
    smoke: &Path,
    unpacked_dir: &Path,
    unpacked_wolf: &Path,
    pin: &str,
) -> Result<(), String> {
    let rev = std::fs::read_to_string(unpacked_dir.join("std").join(STD_REV_FILE))
        .map_err(|e| format!("the unpacked archive has no std/{STD_REV_FILE}: {e}"))?;
    if rev.trim() != pin {
        return Err(format!(
            "the unpacked std/{STD_REV_FILE} says {}, not the pin {pin}",
            rev.trim()
        ));
    }
    let wolf = std::path::absolute(unpacked_wolf).map_err(|e| e.to_string())?;
    smoke_witness(
        smoke,
        &wolf,
        "std_env",
        "`use std.env`",
        "use std.env\n\nfn main() -> !int {\n    print(\"{env.has(\"S204_NEVER_SET\")}\")\n    0\n}\n",
        "false\n",
    )?;
    smoke_witness(
        smoke,
        &wolf,
        "std_time_deadline",
        "`use std.time` (deadline_after, remaining, is_expired)",
        "use std.time\n\nfn main() -> !int {\n    let end = time.deadline_after(time.seconds(60))?\n    \
         print(\"{time.is_expired(end)} {time.as_millis(time.remaining(end)) > 0}\")\n    0\n}\n",
        "false true\n",
    )
}

/// One witness of [`smoke_std`]: `src` as `<smoke>/<dir>/main.lu`, run on the
/// checked tier (`exit(0)` printing exactly `want`) and then natively (the
/// same, or exit 2 with the native tier's refusal by name).
fn smoke_witness(
    smoke: &Path,
    wolf: &Path,
    dir: &str,
    what: &str,
    src: &str,
    want: &str,
) -> Result<(), String> {
    let dir = smoke.join(dir);
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    std::fs::write(dir.join("main.lu"), src).map_err(|e| e.to_string())?;
    let rec = Command::new(wolf)
        .current_dir(&dir)
        .args(["conform-run", "main.lu", "--checked", "--json"])
        .env_remove("WOLF_STD")
        .output()
        .map_err(|e| format!("cannot run {}: {e}", wolf.display()))?;
    let v: serde_json::Value = serde_json::from_slice(&rec.stdout).map_err(|e| {
        format!(
            "checked tier: no observation record ({e}); stderr: {}",
            String::from_utf8_lossy(&rec.stderr)
        )
    })?;
    if v["verdict"] != "exit(0)" || v["stdout_inline"] != want {
        return Err(format!(
            "checked tier: {what} with no std configured answered {} {}, not exit(0) {:?}",
            v["verdict"],
            v["stdout_inline"],
            want.trim_end()
        ));
    }
    let run = Command::new(wolf)
        .current_dir(&dir)
        .args(["run", "main.lu"])
        .env_remove("WOLF_STD")
        .env_remove("WOLF_RT_LIB")
        .output()
        .map_err(|e| format!("cannot run {}: {e}", wolf.display()))?;
    let out = String::from_utf8_lossy(&run.stdout);
    let err = String::from_utf8_lossy(&run.stderr);
    if run.status.success() && out == want {
        eprintln!("dist: smoke — {what} ran from the archive's own std/ (checked and native)");
        Ok(())
    } else if run.status.code() == Some(2) && err.contains("cannot run the native tier") {
        eprintln!(
            "dist: smoke — {what} ran from the archive's own std/ (checked; native unserved here, by name)"
        );
        Ok(())
    } else {
        Err(format!(
            "native tier: {what} with no std configured: {} stdout {out:?} stderr {err}",
            run.status
        ))
    }
}

/// The freestanding target the `no_std` runtime is built for (wolf-lang#592).
const NONE_TARGET: &str = "x86_64-unknown-none";

/// `cargo xtask rt-none` (wolf-lang#592, `[abi.target.none.alloc]`): build the
/// freestanding runtime archive, `libwolf_rt_none.a` — crate
/// `wolf_rt_none` as a staticlib for x86_64-unknown-none, release — at
/// `target/x86_64-unknown-none/release/`, where the driver finds it from
/// a checkout's `wolf`. `Ok(Some(path))` when built; `Ok(None)` when the
/// toolchain has no x86_64-unknown-none target (`rustup target add
/// x86_64-unknown-none`) — a LOUD skip, and a failure under
/// `WOLF_RT_NONE_REQUIRE=1`. Whether the target exists is probed
/// separately (a one-line `no_std` crate), so a compile error in the
/// runtime is never mistaken for an absent target.
fn rt_none() -> Result<Option<PathBuf>, ()> {
    let require = std::env::var("WOLF_RT_NONE_REQUIRE").as_deref() == Ok("1");
    // The target's rustflags (a lane may point `--sysroot` at a private
    // copy of the target's rust-std) apply to the probe as to the build.
    let flags = std::env::var("CARGO_TARGET_X86_64_UNKNOWN_NONE_RUSTFLAGS").unwrap_or_default();
    // Cargo's own answer, which also follows `build.target-dir` (the
    // follow-up to wolf-lang#1187).
    let tdir = xtask::wolf_bin::target_dir().to_path_buf();
    let probe_dir = tdir.join("rt-none-probe");
    let _ = std::fs::create_dir_all(&probe_dir);
    let probe_src = probe_dir.join("probe.rs");
    std::fs::write(&probe_src, "#![no_std]\npub fn probe() {}\n").expect("write probe");
    let rustc = std::env::var("RUSTC").unwrap_or_else(|_| "rustc".to_string());
    let probe = Command::new(rustc)
        .args(flags.split_whitespace())
        .args([
            "--edition",
            "2024",
            "--crate-type",
            "lib",
            "--emit",
            "metadata",
        ])
        .args(["--target", NONE_TARGET, "--out-dir"])
        .arg(&probe_dir)
        .arg(&probe_src)
        .output();
    let target_ok = probe.as_ref().map(|o| o.status.success()).unwrap_or(false);
    if !target_ok {
        let why = probe
            .as_ref()
            .map(|o| {
                String::from_utf8_lossy(&o.stderr)
                    .lines()
                    .next()
                    .unwrap_or("")
                    .to_string()
            })
            .unwrap_or_else(|e| e.to_string());
        if require {
            eprintln!(
                "rt-none: FAILED — WOLF_RT_NONE_REQUIRE=1 and this toolchain cannot build \
                 `no_std` for {NONE_TARGET} ({why}); `rustup target add {NONE_TARGET}`"
            );
            return Err(());
        }
        eprintln!(
            "rt-none: SKIP — this toolchain has no {NONE_TARGET} target ({why}); \
             `rustup target add {NONE_TARGET}` builds libwolf_rt_none.a, and the \
             freestanding allocation witnesses skip loudly without it"
        );
        return Ok(None);
    }
    let ok = Command::new("cargo")
        .args(["rustc", "--quiet", "-p", "wolf_rt_none", "--release"])
        .args(["--target", NONE_TARGET, "--crate-type", "staticlib"])
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    let lib = tdir.join(NONE_TARGET).join("release/libwolf_rt_none.a");
    if !ok || !lib.is_file() {
        eprintln!(
            "rt-none: FAILED — the {NONE_TARGET} build of wolf_rt_none did not produce {}",
            lib.display()
        );
        return Err(());
    }
    eprintln!("rt-none: {}", lib.display());
    Ok(Some(lib))
}

/// `ci/notices.py ARGS`: the third-party notices' own tool. Its answer is
/// its exit code; a host without Python cannot make a release archive.
fn notices(args: &[&str]) -> bool {
    run_notices(args, |cmd| cmd.status()).is_some_and(|s| s.success())
}

fn run_notices<T>(args: &[&str], run: impl Fn(&mut Command) -> std::io::Result<T>) -> Option<T> {
    // On Windows `python3` may be the store's shortcut, which runs nothing.
    let names = if cfg!(windows) {
        ["python", "python3"]
    } else {
        ["python3", "python"]
    };
    for python in names {
        let mut cmd = Command::new(python);
        cmd.args(["-I", "ci/notices.py"]).args(args);
        match run(&mut cmd) {
            Ok(result) => return Some(result),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                eprintln!("notices: cannot run {python}: {e}");
                return None;
            }
        }
    }
    eprintln!("notices: no python3 to run ci/notices.py with");
    None
}

/// Keep ordinary diagnostics at the check; defer only the local Rust
/// advisory until the archive has passed its final smoke.
fn notice_streams(stderr: &str, success: bool) -> (String, String) {
    stderr
        .split_inclusive('\n')
        .partition(|line| !success || !line.starts_with("notices: WARN "))
}

fn dist_success(advisory: &str) -> ExitCode {
    if !advisory.is_empty() {
        eprintln!("{}", advisory.trim_end());
    }
    ExitCode::SUCCESS
}

/// Copies the committed notices NAMES into STAGE under their own names.
/// RUNTIME-NOTICES has a name apart from the compiler's file because
/// tools unpack lupin's archive over this one, and a file both carry
/// would be lupin's.
fn stage_notices(root: &Path, stage: &Path, names: &[&str]) -> std::io::Result<()> {
    for name in names {
        std::fs::copy(
            root.join("crates/wolf_rt/notices").join(name),
            stage.join(name),
        )?;
    }
    Ok(())
}

/// Every release job sets `WOLF_NOTICES_REQUIRE=1`: its archive must be
/// whole. Elsewhere an archive may lack what this host cannot make.
fn notices_required() -> bool {
    std::env::var_os("WOLF_NOTICES_REQUIRE").is_some_and(|v| v == "1")
}

fn dist() -> ExitCode {
    // Stale notices refuse before the build, not after it.
    if !notices(&["check"]) {
        return ExitCode::FAILURE;
    }
    let host = rustc_host_triple();
    prune_dist(Path::new("target/dist"), &host);
    let version = env!("CARGO_PKG_VERSION");
    // Three artifacts, always: `wolf` cannot link a program without
    // `libwolf_rt.a` beside it. Shipping the binary alone is the exact
    // failure `cargo xtask install` exists to prevent, and v0.1.0's
    // first tarballs shipped that way (#62). The third is the C
    // importer worker (`71817eb`): the compiler locates it *next to itself*,
    // so an archive without it is one where `import c` cannot work.
    // The dist build carries the version stamp: this is the build that
    // ships, so it is the one whose `--version` must tell the truth —
    // bare at the release tag (release.yml checks the tag out, so the
    // probe sees it), `+dev.<sha>` anywhere else.
    let mut build = Command::new("cargo");
    build.args([
        "build",
        "--release",
        "-p",
        "wolf_driver",
        "-p",
        "wolf_rt",
        "-p",
        "wolf_cimport",
        "--quiet",
    ]);
    for (k, v) in version_stamp() {
        build.env(k, v);
    }
    if !build.status().map(|s| s.success()).unwrap_or(false) {
        eprintln!("dist: release build failed");
        return ExitCode::FAILURE;
    }
    let exe = if host.contains("windows") {
        "wolf.exe"
    } else {
        "wolf"
    };
    let name = format!("wolf-{version}-{host}");
    let stage = Path::new("target/dist").join(&name);
    let _ = std::fs::remove_dir_all(&stage);
    std::fs::create_dir_all(&stage).expect("mkdir dist stage");
    let wolf_release = xtask::wolf_bin::release(exe);
    std::fs::copy(&wolf_release, stage.join(exe))
        .unwrap_or_else(|e| panic!("stage wolf binary {}: {e}", wolf_release.display()));
    // The staticlib's name is the target's: rustc emits `wolf_rt.lib`
    // on MSVC and `libwolf_rt.a` everywhere else. The windows archive
    // stages it under the MSVC name today for the day wolf-lang#207 teaches the
    // driver to link there — v0.2.0's windows dist failed hunting the
    // unix spelling (the first tag since `7a77edd` added this guard).
    let rt_name = if host.contains("windows") {
        "wolf_rt.lib"
    } else {
        "libwolf_rt.a"
    };
    let rt = xtask::wolf_bin::release(rt_name);
    if !rt.exists() {
        eprintln!(
            "dist: {} missing — the archive would not link",
            rt.display()
        );
        return ExitCode::FAILURE;
    }
    std::fs::copy(&rt, stage.join(rt_name)).expect("stage runtime lib");
    // The C importer worker rides along: `wolf` finds it beside itself,
    // and never links it (`71817eb`).
    let worker_exe = if host.contains("windows") {
        "wolf-cimport-worker.exe"
    } else {
        "wolf-cimport-worker"
    };
    let worker = xtask::wolf_bin::release(worker_exe);
    if !worker.exists() {
        eprintln!(
            "dist: {} missing — `import c` would not work from this archive",
            worker.display()
        );
        return ExitCode::FAILURE;
    }
    std::fs::copy(&worker, stage.join(worker_exe)).expect("stage importer worker");
    // wolf-lang#592: the freestanding runtime (`[abi.target.none.alloc]`) — the
    // same ELF archive on every host, beside `wolf`, where the driver
    // looks for it when a freestanding object allocates. Staged when the
    // toolchain can build it; every CI and release job sets
    // WOLF_RT_NONE_REQUIRE=1, so a shipped archive always carries it.
    let staged_none = match rt_none() {
        Ok(Some(lib)) => {
            std::fs::copy(&lib, stage.join("libwolf_rt_none.a")).expect("stage rt-none");
            true
        }
        Ok(None) => {
            eprintln!("dist: SKIP libwolf_rt_none.a (no {NONE_TARGET} target)");
            false
        }
        Err(()) => return ExitCode::FAILURE,
    };
    // Flatten: the archive is a flat directory, so a nested source path
    // stages under its file name (copying to stage/crates/... panicked
    // on the missing parents — dist only runs on tags, so nothing caught
    // it until the release page did).
    for f in ["README.md", "LICENSE", "crates/wolf_rt/LICENSE-EXCEPTION"] {
        let dest = stage.join(Path::new(f).file_name().expect("named file"));
        std::fs::copy(f, dest).expect("stage metadata file");
    }
    // The third-party notices: every program wolf builds holds the
    // runtime's parts, so the archive says what they are.
    if let Err(e) = stage_notices(
        Path::new("."),
        &stage,
        &["RUNTIME-NOTICES", "THIRD-PARTY-NOTICES"],
    ) {
        eprintln!("dist: cannot stage the notices: {e}");
        return ExitCode::FAILURE;
    }
    if host.ends_with("-linux-gnu") {
        let start = stage.join("START-FILE-NOTICES");
        if !notices(&["start-files", "--out", &start.to_string_lossy()]) {
            if notices_required() {
                return ExitCode::FAILURE;
            }
            eprintln!("dist: SKIP START-FILE-NOTICES (this host cannot name its start files)");
        }
    }
    // The standard library (wolf-lang#415): wolf-std's `std/`
    // at the commit crates/wolf_driver/STD-PIN names, beside the binary,
    // where the driver's default std root looks.
    let std_pin = match stage_std(&stage) {
        Ok(pin) => pin,
        Err(e) => {
            eprintln!("dist: std — {e}");
            return ExitCode::FAILURE;
        }
    };
    // The man page and the shell completions (#250): a packager had
    // neither to install, because neither existed. The binary that just
    // built is the one that emits them, so they cannot be a stale
    // hand-kept copy of the verb table — and staging them here is what
    // puts them in the archive the formula and the PKGBUILD unpack.
    let staged_wolf = stage.join(exe);
    for (arg_a, arg_b, dest) in [
        ("--man", None, "wolf.1"),
        ("--completions", Some("bash"), "wolf.bash"),
        ("--completions", Some("zsh"), "_wolf"),
        ("--completions", Some("fish"), "wolf.fish"),
    ] {
        let mut c = Command::new(&staged_wolf);
        c.arg(arg_a);
        if let Some(b) = arg_b {
            c.arg(b);
        }
        let out = c.output();
        let ok = out.as_ref().map(|o| o.status.success()).unwrap_or(false);
        let Ok(out) = out else {
            eprintln!("dist: cannot run the staged wolf for {dest}");
            return ExitCode::FAILURE;
        };
        if !ok || out.stdout.is_empty() {
            eprintln!("dist: the staged wolf produced no {dest}");
            return ExitCode::FAILURE;
        }
        std::fs::write(stage.join(dest), &out.stdout).expect("stage generated doc");
    }
    let archive = format!("target/dist/{name}.tar.gz");
    if !run_ok("tar", &["-C", "target/dist", "-czf", &archive, &name]) {
        eprintln!("dist: tar failed");
        return ExitCode::FAILURE;
    }
    eprintln!("dist: {archive}");
    let mut check = vec!["archive", archive.as_str()];
    if !notices_required() {
        // A local build may use a newer Rust than the release. The
        // checker still requires the notice files and a wolf runtime.
        check.push("--partial");
    }
    let Some(notices) = run_notices(&check, |cmd| {
        cmd.stdout(std::process::Stdio::inherit()).output()
    }) else {
        return ExitCode::FAILURE;
    };
    let (diagnostics, advisory) = notice_streams(
        &String::from_utf8_lossy(&notices.stderr),
        notices.status.success(),
    );
    eprint!("{diagnostics}");
    if !notices.status.success() {
        eprintln!("dist: {archive} does not carry its third-party notices");
        return ExitCode::FAILURE;
    }
    // The learner path, mechanized (wolf-lang#207): unpack the archive somewhere
    // ELSE, build `corpus/hello.lu` with the unpacked `wolf` (which
    // must find the runtime lib and the importer worker beside itself
    // — nothing from target/ may leak in), run the result, read the
    // greeting. What the release page hands a learner is exactly what
    // this just ran, on every host the dist matrix builds.
    let smoke = Path::new("target/dist/smoke");
    let _ = std::fs::remove_dir_all(smoke);
    std::fs::create_dir_all(smoke).expect("mkdir dist smoke");
    let archive_abs = std::path::absolute(&archive).expect("absolute archive path");
    if !run_ok(
        "tar",
        &[
            "-C",
            "target/dist/smoke",
            "-xzf",
            &archive_abs.to_string_lossy(),
        ],
    ) {
        eprintln!("dist: smoke — cannot unpack {archive}");
        return ExitCode::FAILURE;
    }
    let unpacked_wolf = smoke.join(&name).join(exe);
    if let Err(e) = smoke_std(smoke, &smoke.join(&name), &unpacked_wolf, &std_pin) {
        eprintln!("dist: smoke — the archive's std: {e}");
        return ExitCode::FAILURE;
    }
    // wolf-lang#592: the unpacked `wolf` finds the freestanding runtime beside
    // itself — an allocating kernel builds, and its object gets the
    // archive beside it — with nothing from target/ in reach.
    if staged_none {
        std::fs::write(
            smoke.join("k_alloc.lu"),
            "export fn kmain() -> int {\n    var xs = List[int]()\n    (mut xs).push(7)\n    \
             xs.len\n}\n",
        )
        .expect("write k_alloc.lu");
        let wolf_abs = std::path::absolute(&unpacked_wolf).expect("absolute wolf path");
        let built = Command::new(&wolf_abs)
            .current_dir(smoke)
            .args([
                "build",
                "k_alloc.lu",
                "--target",
                NONE_TARGET,
                "--emit=obj",
                "-o",
                "k.o",
            ])
            .env_remove("WOLF_RT_NONE_LIB")
            .output();
        let ok = built.as_ref().map(|o| o.status.success()).unwrap_or(false);
        if !ok || !smoke.join("k.rt-none.a").is_file() {
            eprintln!(
                "dist: smoke — the unpacked `{}` could not build an allocating {NONE_TARGET} \
                 object with its runtime beside it: {}",
                exe,
                built
                    .as_ref()
                    .map(|o| String::from_utf8_lossy(&o.stderr).into_owned())
                    .unwrap_or_else(|e| e.to_string())
            );
            return ExitCode::FAILURE;
        }
        eprintln!(
            "dist: smoke — an allocating {NONE_TARGET} object built from the unpacked archive"
        );
    }
    let hello = smoke.join(format!("hello{}", std::env::consts::EXE_SUFFIX));
    let build = Command::new(&unpacked_wolf)
        .args(["build", "corpus/hello.lu", "-o"])
        .arg(&hello)
        .env_remove("WOLF_RT_LIB")
        .output();
    let built = build.as_ref().map(|o| o.status.success()).unwrap_or(false);
    if !built {
        // The driver's exit-code contract: 2 is an ENVIRONMENT refusal
        // (BackendError::Environment — this host has no native tier), 1
        // a named refusal of the program. An unserved host is not a broken
        // archive: linux/aarch64 served learners through the checked tier
        // at v0.2.1 and still does. Degrade to that tier BY NAME — print
        // the refusal the learner will see, then prove the checked tier
        // runs the greeting from the unpacked archive. (The v0.2.2 arm
        // archive was lost to the stricter smoke; this is its repair.)
        let env_refusal = build
            .as_ref()
            .map(|o| o.status.code() == Some(2))
            .unwrap_or(false);
        if !env_refusal {
            eprintln!(
                "dist: smoke — the unpacked `{}` could not build corpus/hello.lu (the archive \
                 would not serve a learner)",
                unpacked_wolf.display()
            );
            return ExitCode::FAILURE;
        }
        let refusal = build
            .as_ref()
            .map(|o| String::from_utf8_lossy(&o.stderr).trim().to_string())
            .unwrap_or_default();
        eprintln!("dist: smoke — native tier unserved on this host (exit 2, by name): {refusal}");
        let checked = Command::new(&unpacked_wolf)
            .args(["test", "corpus/hello.lu"])
            .env_remove("WOLF_RT_LIB")
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if !checked {
            eprintln!(
                "dist: smoke — the unpacked `{}` could not run corpus/hello.lu on the checked \
                 tier either (the archive would not serve a learner)",
                unpacked_wolf.display()
            );
            return ExitCode::FAILURE;
        }
        eprintln!(
            "dist: smoke — {} ran corpus/hello.lu on the checked tier from the unpacked \
             archive (native is not served here; the archive still serves a learner)",
            unpacked_wolf.display()
        );
        return dist_success(&advisory);
    }
    let ran = Command::new(&hello).output();
    match ran {
        Ok(o)
            if o.status.success() && String::from_utf8_lossy(&o.stdout).trim() == "hello, wolf" =>
        {
            eprintln!(
                "dist: smoke — {} built and ran corpus/hello.lu from the unpacked archive",
                unpacked_wolf.display()
            );
            dist_success(&advisory)
        }
        Ok(o) => {
            eprintln!(
                "dist: smoke — {} ran with {} and printed {:?}, not the greeting",
                hello.display(),
                o.status,
                String::from_utf8_lossy(&o.stdout)
            );
            ExitCode::FAILURE
        }
        Err(e) => {
            eprintln!("dist: smoke — cannot run {}: {e}", hello.display());
            ExitCode::FAILURE
        }
    }
}

/// `cargo xtask dist-rt [--target x86_64-unknown-linux-musl]
/// [--link-files BUNDLE]` (wolf-lang#949,
/// wolf-lang#935): the musl runtime archive the release publishes beside
/// the host archives — `libwolf_rt.a` for the target, built with PAX's
/// `tools/mkwolf` recipe ([`rel::musl_rustflags`]; the module doc of
/// `xtask::release` says why each flag), staged as
/// `target/dist/wolf-rt-<version>-<target>/` with `LICENSE`,
/// `LICENSE-EXCEPTION`, `RUNTIME-NOTICES` and `SHA256SUMS`, tarred beside it, and the
/// release body's section written to `<stem>.notes.md` with both digests.
/// The target must be installed (`rustup target add`); a build that
/// still asks for one of glibc's large-file names is refused, because it
/// would be the GNU archive under another name.
///
/// `--link-files` names an unpacked musl link bundle (`ci/fetch-entry-bundle`
/// holds each of its members to a digest). Its start files, `libc.a` and
/// `libunwind.a` join the archive with their notices, and `wolf build
/// --static` links with the result. A release passes it.
fn dist_rt(args: &[String]) -> ExitCode {
    let mut target = rel::MUSL_TARGET.to_string();
    let mut bundle: Option<PathBuf> = None;
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--target" => match it.next() {
                Some(t) => target = t.clone(),
                None => {
                    eprintln!("dist-rt: --target needs a triple");
                    return ExitCode::from(2);
                }
            },
            "--link-files" => match it.next() {
                Some(dir) => bundle = Some(PathBuf::from(dir)),
                None => {
                    eprintln!("dist-rt: --link-files needs the unpacked link bundle");
                    return ExitCode::from(2);
                }
            },
            other => {
                eprintln!("dist-rt: unknown argument {other}");
                return ExitCode::from(2);
            }
        }
    }
    if target != rel::MUSL_TARGET {
        eprintln!(
            "dist-rt: only {} is built (wolf-lang#935); {target} is not",
            rel::MUSL_TARGET
        );
        return ExitCode::from(2);
    }
    let version = env!("CARGO_PKG_VERSION");
    let rust = std::fs::read_to_string("rust-toolchain.toml")
        .ok()
        .and_then(|t| {
            t.lines().find_map(|l| {
                l.trim()
                    .strip_prefix("channel")
                    .and_then(|r| r.split('"').nth(1).map(str::to_string))
            })
        })
        .unwrap_or_else(|| "unknown".to_string());
    let src = std::fs::canonicalize(".").expect("the checkout");
    let tdir = src.join("target/dist-rt");
    let registry = std::env::var_os("CARGO_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cargo")))
        .expect("CARGO_HOME or HOME");
    let flags = rel::musl_rustflags(
        &src.to_string_lossy(),
        &tdir.to_string_lossy(),
        &registry.to_string_lossy(),
    );
    eprintln!("dist-rt: RUSTFLAGS={flags}");
    let mut build = Command::new("cargo");
    build
        .args(["build", "--release", "--locked", "--target", &target])
        .args(["-p", "wolf_driver", "-p", "wolf_rt", "-p", "wolf_cimport"])
        .env("CARGO_TARGET_DIR", &tdir)
        .env("RUSTFLAGS", &flags)
        .env_remove("CARGO_ENCODED_RUSTFLAGS");
    for (k, v) in version_stamp() {
        build.env(k, v);
    }
    if !build.status().map(|s| s.success()).unwrap_or(false) {
        eprintln!(
            "dist-rt: the {target} build failed (is the target installed? `rustup target add {target}`)"
        );
        return ExitCode::FAILURE;
    }
    let lib = tdir.join(&target).join("release/libwolf_rt.a");
    let Ok(lib_bytes) = std::fs::metadata(&lib).map(|m| m.len()) else {
        eprintln!("dist-rt: the build left no {}", lib.display());
        return ExitCode::FAILURE;
    };
    // The glibc-only names, by `nm -u` (undefined symbols): the archive
    // ligature's link failed on asked for `open64` and `fstat64`.
    match Command::new("nm").arg("-u").arg(&lib).output() {
        Ok(o) if o.status.success() => {
            let text = String::from_utf8_lossy(&o.stdout);
            let asked: Vec<&str> = rel::GLIBC_ONLY_SYMBOLS
                .iter()
                .copied()
                .filter(|s| text.split_whitespace().any(|w| w == *s))
                .collect();
            let undefined = text
                .lines()
                .filter(|l| l.trim_start().starts_with("U "))
                .count();
            if !asked.is_empty() {
                eprintln!(
                    "dist-rt: {} still asks for {} — not a musl runtime",
                    lib.display(),
                    asked.join(", ")
                );
                return ExitCode::FAILURE;
            }
            eprintln!(
                "dist-rt: {undefined} undefined symbol(s), none of {}",
                rel::GLIBC_ONLY_SYMBOLS.join(", ")
            );
        }
        _ => {
            eprintln!("dist-rt: `nm -u` could not read {}", lib.display());
            return ExitCode::FAILURE;
        }
    }
    let dist = Path::new("target/dist");
    let stem = rel::rt_archive_stem(version);
    let stage = dist.join(&stem);
    let archive = dist.join(format!("{stem}.tar.gz"));
    let _ = std::fs::remove_dir_all(&stage);
    let _ = std::fs::remove_file(&archive);
    std::fs::create_dir_all(&stage).expect("mkdir dist-rt stage");
    std::fs::copy(&lib, stage.join("libwolf_rt.a")).expect("stage libwolf_rt.a");
    for f in ["LICENSE", "crates/wolf_rt/LICENSE-EXCEPTION"] {
        let dest = stage.join(Path::new(f).file_name().expect("named file"));
        std::fs::copy(f, dest).expect("stage a license file");
    }
    if let Err(e) = stage_notices(Path::new("."), &stage, &["RUNTIME-NOTICES"]) {
        eprintln!("dist-rt: cannot stage the notices: {e}");
        return ExitCode::FAILURE;
    }
    let lib_digest = match sha256_file(&stage.join("libwolf_rt.a")) {
        Ok(d) => d,
        Err(e) => {
            eprintln!("dist-rt: {e}");
            return ExitCode::FAILURE;
        }
    };
    let mut sums = format!("{lib_digest}  libwolf_rt.a\n");
    if let Some(bundle) = &bundle {
        match stage_link_files(bundle, &stage) {
            Ok(more) => sums.push_str(&more),
            Err(e) => {
                eprintln!("dist-rt: --link-files: {e}");
                return ExitCode::FAILURE;
            }
        }
    }
    std::fs::write(stage.join("SHA256SUMS"), sums).expect("write SHA256SUMS");
    if !run_ok(
        "tar",
        &[
            "-C",
            "target/dist",
            "-czf",
            &archive.to_string_lossy(),
            &stem,
        ],
    ) {
        eprintln!("dist-rt: tar failed");
        return ExitCode::FAILURE;
    }
    if !notices(&["check"]) || !notices(&["archive", &archive.to_string_lossy()]) {
        eprintln!("dist-rt: the archive does not carry its third-party notices");
        return ExitCode::FAILURE;
    }
    let archive_digest = match sha256_file(&archive) {
        Ok(d) => d,
        Err(e) => {
            eprintln!("dist-rt: {e}");
            return ExitCode::FAILURE;
        }
    };
    let notes = rel::rt_notes(version, &rust, &archive_digest, &lib_digest, lib_bytes);
    let notes_path = dist.join(format!("{stem}.notes.md"));
    std::fs::write(&notes_path, &notes).expect("write the notes section");
    eprintln!("dist-rt: {}", archive.display());
    eprintln!("dist-rt: libwolf_rt.a sha256 {lib_digest} ({lib_bytes} bytes)");
    eprintln!("dist-rt: {stem}.tar.gz sha256 {archive_digest}");
    eprintln!(
        "dist-rt: the release body's section is {}",
        notes_path.display()
    );
    ExitCode::SUCCESS
}

/// Copy the link bundle's [`rel::LINK_FILES`] into `stage` with one notices
/// file for them; answers their `SHA256SUMS` lines.
fn stage_link_files(bundle: &Path, stage: &Path) -> Result<String, String> {
    let mut notices = String::from("NOTICES FOR THE STATIC LINK FILES\n");
    for (what, path) in rel::LINK_LICENCES {
        let path = bundle.join(path);
        let text =
            std::fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        let bar = "=".repeat(100);
        notices.push_str(&format!("\n{bar}\n{what}\n{bar}\n{}\n", text.trim_end()));
    }
    std::fs::write(stage.join(rel::LINK_NOTICES), notices).map_err(|e| e.to_string())?;
    for name in rel::LINK_FILES {
        let from = bundle.join("sysroot").join(name);
        std::fs::copy(&from, stage.join(name)).map_err(|e| format!("{}: {e}", from.display()))?;
    }
    let mut sums = String::new();
    for name in rel::LINK_FILES.into_iter().chain([rel::LINK_NOTICES]) {
        sums.push_str(&format!("{}  {name}\n", sha256_file(&stage.join(name))?));
    }
    Ok(sums)
}

/// A file's SHA-256, by the host's own tool (`sha256sum`, or macOS's
/// `shasum -a 256`): xtask carries no hashing crate (the thin dependency graph).
fn sha256_file(path: &Path) -> Result<String, String> {
    let tries: [(&str, &[&str]); 2] = [("sha256sum", &[]), ("shasum", &["-a", "256"])];
    for (tool, pre) in tries {
        let Ok(o) = Command::new(tool).args(pre).arg(path).output() else {
            continue;
        };
        if !o.status.success() {
            return Err(format!("{tool} {}: {}", path.display(), o.status));
        }
        let text = String::from_utf8_lossy(&o.stdout);
        let hex = text
            .split_whitespace()
            .next()
            .unwrap_or("")
            .to_ascii_lowercase();
        if hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Ok(hex);
        }
        return Err(format!("{tool} printed no digest for {}", path.display()));
    }
    Err("neither sha256sum nor shasum is on PATH".to_string())
}

/// `cargo xtask release-readback --notes FILE --assets DIR` (wolf-lang#949,
/// wolf-lang#935; wolf-lang#897 item 3's read-back, in the workflow): every file in
/// DIR hashed twice, the musl archive unpacked and its `libwolf_rt.a`
/// hashed twice, and [`rel::readback`]'s verdict over the release body
/// in FILE. release.yml runs it on the draft's assets before `publish`
/// (and on a dry run's artifacts); exit 1 names every failure.
fn release_readback_cmd(args: &[String]) -> ExitCode {
    let mut notes: Option<PathBuf> = None;
    let mut assets: Option<PathBuf> = None;
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match (a.as_str(), it.next()) {
            ("--notes", Some(v)) => notes = Some(PathBuf::from(v)),
            ("--assets", Some(v)) => assets = Some(PathBuf::from(v)),
            _ => {
                eprintln!("usage: cargo xtask release-readback --notes FILE --assets DIR");
                return ExitCode::from(2);
            }
        }
    }
    let (Some(notes), Some(assets)) = (notes, assets) else {
        eprintln!("usage: cargo xtask release-readback --notes FILE --assets DIR");
        return ExitCode::from(2);
    };
    let Ok(body) = std::fs::read_to_string(&notes) else {
        eprintln!("release-readback: cannot read {}", notes.display());
        return ExitCode::FAILURE;
    };
    let mut names: Vec<String> = match std::fs::read_dir(&assets) {
        Ok(rd) => rd
            .flatten()
            .filter(|e| e.path().is_file())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect(),
        Err(e) => {
            eprintln!("release-readback: {}: {e}", assets.display());
            return ExitCode::FAILURE;
        }
    };
    names.sort();
    let twice = |p: &Path, name: &str| -> Result<ReadBack, String> {
        Ok(ReadBack {
            name: name.to_string(),
            first: sha256_file(p)?,
            second: sha256_file(p)?,
        })
    };
    let mut files = Vec::new();
    for n in &names {
        match twice(&assets.join(n), n) {
            Ok(r) => files.push(r),
            Err(e) => {
                eprintln!("release-readback: {e}");
                return ExitCode::FAILURE;
            }
        }
    }
    let version = env!("CARGO_PKG_VERSION");
    let stem = rel::rt_archive_stem(version);
    let mut lib = None;
    if names.iter().any(|n| *n == format!("{stem}.tar.gz")) {
        let unpack = std::env::temp_dir().join(format!("wolf-readback-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&unpack);
        std::fs::create_dir_all(&unpack).expect("mkdir readback unpack");
        let tarball = std::path::absolute(assets.join(format!("{stem}.tar.gz")))
            .expect("absolute archive path");
        if run_ok(
            "tar",
            &[
                "-C",
                &unpack.to_string_lossy(),
                "-xzf",
                &tarball.to_string_lossy(),
            ],
        ) {
            let inner = unpack.join(&stem).join("libwolf_rt.a");
            if inner.is_file() {
                match twice(&inner, "libwolf_rt.a") {
                    Ok(r) => {
                        let sums = std::fs::read_to_string(unpack.join(&stem).join("SHA256SUMS"))
                            .unwrap_or_default();
                        if !sums.contains(&r.first) {
                            eprintln!(
                                "release-readback: the archive's SHA256SUMS does not name its                                  libwolf_rt.a ({})",
                                r.first
                            );
                            return ExitCode::FAILURE;
                        }
                        let held: Vec<String> = std::fs::read_dir(unpack.join(&stem))
                            .into_iter()
                            .flatten()
                            .flatten()
                            .map(|e| e.file_name().to_string_lossy().into_owned())
                            .collect();
                        let missing = rel::missing_link_files(&held, &sums);
                        if !missing.is_empty() {
                            eprintln!(
                                "release-readback: `wolf build --static` cannot link with the \
                                 musl archive: it holds or sums no {}",
                                missing.join(", ")
                            );
                            return ExitCode::FAILURE;
                        }
                        lib = Some(r);
                    }
                    Err(e) => {
                        eprintln!("release-readback: {e}");
                        return ExitCode::FAILURE;
                    }
                }
            }
        }
        let _ = std::fs::remove_dir_all(&unpack);
    }
    match rel::readback(version, &body, &files, lib.as_ref()) {
        Ok(table) => {
            for row in &table {
                println!("{row}");
            }
            eprintln!(
                "release-readback: {} file(s) read twice, the musl runtime's digests in the notes: \
                 GREEN",
                table.len()
            );
            ExitCode::SUCCESS
        }
        Err(bad) => {
            for b in &bad {
                eprintln!("release-readback: RED: {b}");
            }
            ExitCode::FAILURE
        }
    }
}

fn rustc_host_triple() -> String {
    let out = Command::new("rustc")
        .args(["-vV"])
        .output()
        .expect("rustc -vV");
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .find_map(|l| l.strip_prefix("host: ").map(str::to_string))
        .expect("host triple in rustc -vV")
}

// --------------------------------------------------------------- helpers --

fn run_ok(cmd: &str, args: &[&str]) -> bool {
    Command::new(cmd)
        .args(args)
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

fn touch(path: &Path) {
    let now = std::fs::read(path).expect("touch: read");
    std::fs::write(path, now).expect("touch: write");
}

/// The canonical-style version (the stability tiers), read textually from
/// wolf_fmt so xtask stays independent of compiler crates. Stamped into
/// JSONL report metadata so style churn never silently invalidates data.
fn style_version() -> String {
    std::fs::read_to_string("crates/wolf_fmt/src/lib.rs")
        .ok()
        .and_then(|s| {
            s.lines()
                .find(|l| l.contains("pub const STYLE_VERSION"))
                .and_then(|l| l.split('"').nth(1).map(str::to_string))
        })
        .unwrap_or_else(|| "unknown".into())
}

/// HEAD's abbreviated sha at a FIXED width (#301). A bare `--short`
/// lets git pick the length from the clone's object count, so the same
/// revision stamped `+dev.e0ce018` on a long-lived checkout and
/// `+dev.e0ce0189` from a fresh clone, and wolf-book's byte-compared
/// `--version` transcripts went red in CI alone. The stamp is the version rule's pin
/// clause; a pin whose text depends on who cloned is not a pin. Seven
/// is what every published stamp has printed and what lupin's own
/// build.rs pins (`--short=7`); git still lengthens past it only to
/// disambiguate, which no consumer has yet seen. Anything that
/// reproduces this stamp by hand (wolf-book's `book.yml`) must spell
/// the same `--short=7`.
const STAMP_SHA_WIDTH: usize = 7;

fn git_short_sha() -> String {
    Command::new("git")
        .args(["rev-parse", &format!("--short={STAMP_SHA_WIDTH}"), "HEAD"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_else(|| "unknown".into())
}

fn perf_available() -> bool {
    Command::new("perf")
        .args(["stat", "-e", "instructions:u", "-x,", "true"])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

fn perf_instructions(bin: &Path, arg: &str) -> Option<f64> {
    let out = Command::new("perf")
        .args(["stat", "-e", "instructions:u", "-x,"])
        .arg(bin)
        .arg(arg)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    // -x, puts the counter in field 1 of stderr
    let err = String::from_utf8_lossy(&out.stderr);
    err.lines()
        .find(|l| l.contains("instructions"))
        .and_then(|l| l.split(',').next())
        .and_then(|n| n.trim().parse::<f64>().ok())
}

fn max_rss_kb(cmd: &str, args: &[&str]) -> Option<f64> {
    let time = Path::new("/usr/bin/time");
    if !time.exists() {
        return None;
    }
    let out = Command::new(time)
        .arg("-v")
        .arg(cmd)
        .args(args)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let err = String::from_utf8_lossy(&out.stderr);
    err.lines()
        .find(|l| l.contains("Maximum resident set size"))
        .and_then(|l| l.rsplit(':').next())
        .and_then(|n| n.trim().parse::<f64>().ok())
}

// ------------------------------------------------------------ deps-check --

/// Enforce the locked crate dependency direction: each workspace
/// crate may depend only on the workspace crates in its allowlist.
/// `cargo xtask prelude-diff <tagA> <tagB> [--markdown]` (wolf-lang#591, #586):
/// the prelude names `tagB` adds and removes against `tagA`, read from
/// each revision's `spec/prelude.json` (or its `prelude.rs` tables when
/// it predates that file). `--markdown` prints the paragraph the
/// CHANGELOG's "Read this before you bump the pin" carries. Exit 0 with
/// a report (an empty diff is a report too); 2 on a usage error or an
/// unreadable revision.
fn prelude_diff_cmd(args: &[String]) -> ExitCode {
    let markdown = args.iter().any(|a| a == "--markdown");
    let revs: Vec<&String> = args.iter().filter(|a| *a != "--markdown").collect();
    let [ra, rb] = revs.as_slice() else {
        eprintln!("usage: cargo xtask prelude-diff <tagA> <tagB> [--markdown]");
        return ExitCode::from(2);
    };
    let here = Path::new(".");
    let lists = xtask::prelude::at_rev(here, ra)
        .and_then(|a| xtask::prelude::at_rev(here, rb).map(|b| (a, b)));
    let (a, b) = match lists {
        Ok(v) => v,
        Err(e) => {
            eprintln!("prelude-diff: {e}");
            return ExitCode::from(2);
        }
    };
    let d = xtask::prelude::diff(&a, &b);
    if markdown {
        print!("{}", xtask::prelude::render_markdown(ra, rb, &d));
    } else {
        print!("{}", xtask::prelude::render_text(ra, &a, rb, &b, &d));
    }
    ExitCode::SUCCESS
}

fn deps_check() -> ExitCode {
    // crate -> workspace crates it MAY depend on. wolf_driver is the top and
    // unrestricted; xtask may not depend on workspace crates at all.
    let allowed: BTreeMap<&str, Option<&[&str]>> = BTreeMap::from([
        ("wolf_span", Some(&[][..])),
        ("wolf_diag", Some(&["wolf_span"][..])),
        ("wolf_lex", Some(&["wolf_span", "wolf_diag"][..])),
        ("wolf_ast", Some(&["wolf_span"][..])),
        (
            "wolf_parse",
            Some(&["wolf_span", "wolf_diag", "wolf_lex", "wolf_ast"][..]),
        ),
        (
            "wolf_sema",
            Some(&["wolf_span", "wolf_diag", "wolf_ast", "wolf_parse"][..]),
        ),
        (
            "wolf_mem",
            Some(&["wolf_span", "wolf_diag", "wolf_ast", "wolf_sema"][..]),
        ),
        (
            "wolf_wir",
            Some(
                &[
                    "wolf_span",
                    "wolf_diag",
                    "wolf_ast",
                    "wolf_sema",
                    "wolf_mem",
                ][..],
            ),
        ),
        (
            "wolf_fmt",
            Some(
                &[
                    "wolf_span",
                    "wolf_diag",
                    "wolf_lex",
                    "wolf_ast",
                    "wolf_parse",
                ][..],
            ),
        ),
        // The backend interface: the PERMANENT seam of the
        // codegen story — `wir ← backend ← codegen_clif ← driver`.
        // It must NEVER depend on Cranelift; the red-test for a
        // deliberate wolf_backend → cranelift edge lives in the
        // acceptance (external crates are caught by the crate's own
        // dependency review, workspace direction by this list).
        (
            "wolf_backend",
            Some(&["wolf_span", "wolf_diag", "wolf_wir"][..]),
        ),
        // wolf_rt appears here for the shared trap-kind/symbol tables
        // (single authority for codegen and the runtime); wolf_rt
        // itself stays dependency-thin and never sees the
        // compiler.
        (
            "wolf_codegen_clif",
            Some(
                &[
                    "wolf_span",
                    "wolf_diag",
                    "wolf_wir",
                    "wolf_backend",
                    "wolf_rt",
                ][..],
            ),
        ),
        // wolf_rt for the same reason as the Cranelift tier: the shared
        // trap-kind table (single authority for codegen and runtime).
        (
            "wolf_codegen_llvm",
            Some(
                &[
                    "wolf_span",
                    "wolf_diag",
                    "wolf_wir",
                    "wolf_backend",
                    "wolf_rt",
                ][..],
            ),
        ),
        // The editor stack: wolf_query is the compiler-side query
        // contract over the analysis pipeline; wolf_lsp is the
        // transport-only shim and sees no compiler internals beyond it.
        (
            "wolf_query",
            Some(
                &[
                    "wolf_span",
                    "wolf_diag",
                    "wolf_lex",
                    "wolf_ast",
                    "wolf_parse",
                    "wolf_sema",
                    "wolf_fmt",
                ][..],
            ),
        ),
        (
            "wolf_lsp",
            Some(&["wolf_span", "wolf_diag", "wolf_query"][..]),
        ),
        // The documentation generator (`de9ad24`): a CLIENT of the query
        // contract, exactly like the LSP shim. It renders and never
        // analyzes — it reaches sema only for the item-signature
        // pretty-printer and the visibility enum, so a doc page cannot
        // describe a type the compiler did not resolve.
        (
            "wolf_doc",
            Some(&["wolf_span", "wolf_diag", "wolf_sema", "wolf_query"][..]),
        ),
        // The C header importer INTERFACE (`71817eb`, c10): the artifact,
        // its serialization, the worker process contract and the
        // cache. It must NEVER link a C frontend — the worker is a
        // separate executable the compiler locates at run time (the
        // swappable-importer requirement, and the only way libclang can
        // exist in this story without a build script inside the
        // compiler). Its whole third-party surface is blake3.
        ("wolf_cimport", Some(&["wolf_span", "wolf_diag"][..])),
        // The package manager (`9107242`): formats + resolution only — it
        // lexes manifests with the compiler's own lexer (one grammar,
        // no build scripts) and never sees sema; the driver wires resolution into
        // module loading, not this crate. It reaches wolf_cimport for
        // the `c: { }` recipe type: the manifest declares C
        // dependencies, and the importer owns what a declaration means.
        (
            "wolf_pkg",
            Some(&["wolf_span", "wolf_diag", "wolf_lex", "wolf_cimport"][..]),
        ),
        // wolf_rt links into user programs: dependency-thin by law.
        ("wolf_rt", Some(&["wolf_span"][..])),
        // wolf-lang#592: the freestanding runtime links into kernels — no
        // workspace dependency at all (it shares wolf_rt's list/map
        // SOURCE by `#[path]`, never the crate).
        ("wolf_rt_none", Some(&[][..])),
        ("wolf_driver", None), // top of the graph: unrestricted
        ("xtask", Some(&[][..])),
    ]);

    let out = Command::new("cargo")
        .args(["metadata", "--format-version", "1", "--no-deps"])
        .output()
        .expect("cargo metadata failed to run");
    if !out.status.success() {
        eprintln!("deps-check: cargo metadata failed");
        return ExitCode::FAILURE;
    }
    let meta: serde_json::Value =
        serde_json::from_slice(&out.stdout).expect("cargo metadata: invalid json");

    let mut violations = 0u32;
    for pkg in meta["packages"].as_array().expect("packages") {
        let name = pkg["name"].as_str().expect("name");
        let Some(entry) = allowed.get(name) else {
            eprintln!("deps-check: crate `{name}` has no allowlist entry — add it to xtask");
            violations += 1;
            continue;
        };
        let Some(allow) = entry else { continue };
        for dep in pkg["dependencies"].as_array().expect("deps") {
            let dep_name = dep["name"].as_str().expect("dep name");
            if allowed.contains_key(dep_name) && !allow.contains(&dep_name) {
                eprintln!("deps-check: ILLEGAL EDGE {name} -> {dep_name}");
                violations += 1;
            }
            // The backend seam: the interface crate must NEVER see
            // Cranelift (any dependency kind — dev/build included).
            // c12 replaces the Cranelift crate wholesale; an edge here
            // would make the permanent artifact depend on the
            // disposable one.
            if name == "wolf_backend" && dep_name.starts_with("cranelift") {
                eprintln!(
                    "deps-check: ILLEGAL EDGE {name} -> {dep_name} \
                     (the backend interface must never depend on Cranelift, s28)"
                );
                violations += 1;
            }
        }
    }
    if violations > 0 {
        eprintln!(
            "deps-check: {violations} violation(s) — the crate graph direction is locked (s00)"
        );
        ExitCode::FAILURE
    } else {
        eprintln!("deps-check: crate graph direction ok");
        ExitCode::SUCCESS
    }
}

#[cfg(test)]
mod release_notes_tests {
    use super::release_notes;

    const DOC: &str = "\
# Changelog

## Unreleased

### something in flight

not this.

## 0.2.2 — 2026-09-02

THE LEARNERS' RELEASE.

```text
## this heading is quoted, not a section
wolf build: cannot compile this yet
```

[`docs/platforms.md`](docs/platforms.md) is the per-host ledger.

## 0.2.1 — 2026-09-01

THE LETTER AND THE ARCHIVE.
";

    /// The entry for the tag, and only it: `## Unreleased` above and the
    /// previous release below are both somebody else's section.
    #[test]
    fn the_entry_for_the_tag_is_cut_at_the_next_release() {
        let notes = release_notes(DOC, "v0.2.2").expect("0.2.2 has an entry");
        assert!(notes.starts_with("THE LEARNERS' RELEASE."), "{notes}");
        assert!(!notes.contains("something in flight"), "{notes}");
        assert!(!notes.contains("THE LETTER AND THE ARCHIVE"), "{notes}");
        // The heading itself is the release title; the body starts under it.
        assert!(!notes.contains("## 0.2.2"), "{notes}");
    }

    /// #214 named this one: the 0.2.2 entry quotes a refusal inside a
    /// fence, and a `## ` line in a fence is content. Cutting there would
    /// truncate the body two paragraphs in and lose the link below it.
    #[test]
    fn a_heading_inside_a_fenced_block_is_content() {
        let notes = release_notes(DOC, "v0.2.2").expect("0.2.2 has an entry");
        assert!(notes.contains("## this heading is quoted"), "{notes}");
        assert!(
            notes.contains("[`docs/platforms.md`](docs/platforms.md)"),
            "{notes}"
        );
    }

    /// The tag's `v` is optional, and a version that merely starts the
    /// same is a different release.
    #[test]
    fn the_version_is_matched_whole() {
        assert!(release_notes(DOC, "0.2.1").is_ok());
        let err = release_notes(DOC, "v0.2.20").expect_err("no such entry");
        assert!(err.contains("0.2.20"), "{err}");
    }

    /// A pre-release tag reads the entry of the release it rehearses
    /// (r21: `v0.2.16-rc.1` proved #226's fix on the real 0.2.16 notes).
    /// Everything after the first `-` is the rehearsal's name, not a
    /// version.
    #[test]
    fn a_pre_release_tag_reads_the_release_entry() {
        let notes = release_notes(DOC, "v0.2.2-rc.1").expect("0.2.2 has an entry");
        assert!(notes.starts_with("THE LEARNERS' RELEASE."), "{notes}");
        let err = release_notes(DOC, "v0.2.20-rc.1").expect_err("no such entry");
        assert!(err.contains("0.2.20"), "{err}");
    }

    /// A tag with no entry fails LOUDLY — an empty release body is what
    /// this closes, so producing one silently would be the bug.
    #[test]
    fn a_tag_with_no_entry_is_an_error() {
        let err = release_notes(DOC, "v9.9.9").expect_err("no such entry");
        assert!(err.contains("#214"), "{err}");
    }

    /// The real CHANGELOG, at the entry #214 was filed about: the
    /// paragraph a learner should have seen on the v0.2.2 release page.
    #[test]
    fn the_repos_own_changelog_yields_the_0_2_2_entry() {
        let md = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/../CHANGELOG.md"))
            .expect("read CHANGELOG.md");
        let notes = release_notes(&md, "v0.2.2").expect("0.2.2 is released");
        assert!(
            notes.starts_with("THE LEARNERS' RELEASE."),
            "{}",
            &notes[..80]
        );
        assert!(
            notes.contains("windows-native serves no"),
            "the fenced refusal survives"
        );
        assert!(notes.contains("It pairs with **lupin 0.1.22**"));
        assert!(
            !notes.contains("\n## 0.2.1"),
            "the previous release is not in it"
        );
    }
}

#[cfg(test)]
mod dist_prune_tests {
    use super::stale_dist_entries;

    fn names(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    /// #212: a version bump renames the archive, the staged tree and
    /// the unpacked smoke tree, so every earlier version's set outlived
    /// every later run. All of them go, this version's included — it is
    /// about to be rewritten, and a half-written archive must never
    /// survive a failed build into `release.yml`'s upload glob.
    #[test]
    fn every_prior_artifact_for_this_target_is_stale() {
        assert_eq!(
            stale_dist_entries(
                &names(&[
                    "wolf-0.2.1-aarch64-apple-darwin",
                    "wolf-0.2.1-aarch64-apple-darwin.tar.gz",
                    "wolf-0.2.2-aarch64-apple-darwin",
                    "wolf-0.2.2-aarch64-apple-darwin.tar.gz",
                    "smoke",
                ]),
                "aarch64-apple-darwin"
            ),
            names(&[
                "smoke",
                "wolf-0.2.1-aarch64-apple-darwin",
                "wolf-0.2.1-aarch64-apple-darwin.tar.gz",
                "wolf-0.2.2-aarch64-apple-darwin",
                "wolf-0.2.2-aarch64-apple-darwin.tar.gz",
            ])
        );
    }

    /// Another target's archive is not this run's to delete: the
    /// release matrix builds one host per job, and c13's
    /// cross-compilation will put several in one directory.
    #[test]
    fn another_targets_artifacts_are_left_alone() {
        assert_eq!(
            stale_dist_entries(
                &names(&[
                    "wolf-0.2.2-x86_64-unknown-linux-gnu",
                    "wolf-0.2.2-x86_64-unknown-linux-gnu.tar.gz",
                    "wolf-0.2.2-aarch64-unknown-linux-gnu.tar.gz",
                    "wolf-0.2.2-aarch64-apple-darwin.tar.gz",
                ]),
                "aarch64-apple-darwin"
            ),
            names(&["wolf-0.2.2-aarch64-apple-darwin.tar.gz"])
        );
    }

    /// The pruner removes only what it names: nothing that is not an
    /// artifact of this command is touched, whatever else shares
    /// `target/dist`.
    #[test]
    fn unrelated_names_are_never_pruned() {
        assert!(
            stale_dist_entries(
                &names(&["notes.txt", "wolf.tar.gz", "wolfram-aarch64-apple-darwin"]),
                "aarch64-apple-darwin"
            )
            .is_empty()
        );
    }
}

#[cfg(test)]
mod version_stamp_tests {
    use super::{STAMP_SHA_WIDTH, git_short_sha, release_stamp};

    /// The version rule's grant and refusals: only this workspace's own `v{version}`
    /// tag at HEAD earns the release stamp.
    #[test]
    fn the_release_stamp_needs_the_exact_tag() {
        let tags = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(
            release_stamp(&tags(&["v0.2.0"]), "0.2.0"),
            Some("v0.2.0".into())
        );
        // Other tags at HEAD do not confuse the probe.
        assert_eq!(
            release_stamp(&tags(&["nightly", "v0.2.0"]), "0.2.0"),
            Some("v0.2.0".into())
        );
        // A different version's tag is not this build's release.
        assert_eq!(release_stamp(&tags(&["v0.1.0"]), "0.2.0"), None);
        // No tags at HEAD: a trunk build, dev by definition.
        assert_eq!(release_stamp(&[], "0.2.0"), None);
    }

    /// #301: the stamp's commit clause is exactly `STAMP_SHA_WIDTH` hex
    /// characters, whatever the clone's object count — the same revision
    /// stamps the same string from every checkout. `unknown` (no git, or
    /// not a repository) is the one other answer and is not a sha.
    #[test]
    fn the_stamp_sha_has_a_fixed_width() {
        let sha = git_short_sha();
        if sha == "unknown" {
            return; // not a git checkout (a tarball): unstamped by design
        }
        assert_eq!(
            sha.len(),
            STAMP_SHA_WIDTH,
            "git abbreviated HEAD to {} characters, not {STAMP_SHA_WIDTH}: {sha}",
            sha.len()
        );
        assert!(sha.chars().all(|c| c.is_ascii_hexdigit()), "{sha}");
    }
}

#[cfg(test)]
mod std_pin_tests {
    use super::{STD_CHECKOUT_ROOT, STD_PIN_FILE, copy_tree, parse_std_pin};

    const SHA: &str = "87ba16208da8ea642dd463fa89ff3a1ec80ceba1";

    /// The checked-in pin parses, and to a full sha: the
    /// file dist reads is the file this test reads.
    #[test]
    fn the_checked_in_pin_parses() {
        let text = std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../crates/wolf_driver/STD-PIN"
        ))
        .expect(STD_PIN_FILE);
        let pin = parse_std_pin(&text).expect("STD-PIN parses");
        assert_eq!(pin.len(), 40);
    }

    /// wolf-lang#769: the fetched std lives outside `target/`, whose cache cleaner
    /// (`Swatinem/rust-cache`) walks every directory there as cargo's,
    /// and the checkout is never committed.
    #[test]
    fn the_std_checkout_is_outside_target_and_ignored() {
        let root = std::path::Path::new(STD_CHECKOUT_ROOT);
        assert!(root.is_relative(), "{STD_CHECKOUT_ROOT}");
        assert!(
            !root.starts_with("target"),
            "{STD_CHECKOUT_ROOT} is under target/, where rust-cache's post step cleans"
        );
        let ignore = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/../.gitignore"))
            .expect(".gitignore");
        let want = format!("{STD_CHECKOUT_ROOT}/");
        assert!(
            ignore.lines().any(|l| l.trim() == want),
            ".gitignore does not name {want}"
        );
    }

    /// One key line, comments ignored; every other shape is refused.
    #[test]
    fn a_pin_names_exactly_one_full_commit() {
        let ok = format!("# why\n\nwolf-std-commit = {SHA}\n");
        assert_eq!(parse_std_pin(&ok), Ok(SHA.to_string()));
        assert_eq!(
            parse_std_pin(&format!("wolf-std-commit={SHA}")),
            Ok(SHA.to_string())
        );
        for bad in [
            String::from("# nothing\n"),
            String::from("wolf-std-commit = 87ba162\n"),
            format!("wolf-std-commit = {}\n", SHA.to_uppercase()),
            format!("wolf-std-commit = {SHA}\nwolf-std-commit = {SHA}\n"),
            format!("wolf-std-rev = {SHA}\n"),
            format!("wolf-std-commit {SHA}\n"),
        ] {
            assert!(parse_std_pin(&bad).is_err(), "accepted: {bad:?}");
        }
    }

    /// The staged tree is the source tree's files, nested, byte for byte.
    #[test]
    fn copy_tree_copies_nested_files() {
        let base = std::env::temp_dir().join(format!("xtask-copy-tree-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("a/net/http")).unwrap();
        std::fs::write(base.join("a/env.lu"), "e").unwrap();
        std::fs::write(base.join("a/net/http/h.lu"), "h").unwrap();
        assert_eq!(copy_tree(&base.join("a"), &base.join("b")), Ok(2));
        assert_eq!(std::fs::read(base.join("b/net/http/h.lu")).unwrap(), b"h");
        assert_eq!(std::fs::read(base.join("b/env.lu")).unwrap(), b"e");
        let _ = std::fs::remove_dir_all(&base);
    }
}

#[cfg(test)]
mod notices_tests {
    use super::{notice_streams, stage_notices};
    use std::path::Path;

    #[test]
    fn only_successful_rust_advisories_are_deferred() {
        let warning = "notices: WARN a local build uses its own Rust libraries.\n";
        let diagnostic = "python: other diagnostic\n";
        let stderr = format!("{warning}{diagnostic}");
        assert_eq!(
            notice_streams(&stderr, true),
            (diagnostic.into(), warning.into())
        );
        assert_eq!(notice_streams(&stderr, false), (stderr, String::new()));
        assert_eq!(notice_streams("", true), (String::new(), String::new()));
    }

    #[test]
    fn the_notices_are_staged_whole_under_their_own_names() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("the workspace root");
        let stage = std::env::temp_dir().join(format!("xtask-notices-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&stage);
        std::fs::create_dir_all(&stage).expect("mkdir stage");
        let names = ["RUNTIME-NOTICES", "THIRD-PARTY-NOTICES"];
        stage_notices(root, &stage, &names).expect("stage the notices");
        for name in names {
            let committed = std::fs::read(root.join("crates/wolf_rt/notices").join(name));
            let staged = std::fs::read(stage.join(name));
            assert!(
                staged.is_ok() && staged.ok() == committed.ok(),
                "{name} is not staged whole"
            );
        }
        assert!(
            stage_notices(root, &stage, &["ABSENT-NOTICES"]).is_err(),
            "a notices file that is not there must refuse"
        );
        let _ = std::fs::remove_dir_all(&stage);
    }
}

/// The #281 control arm, exercised on every run of the xtask suite: the
/// diff itself is pure, so its teeth are felt without a corpus, two
/// interpreters and ninety seconds.
#[cfg(test)]
mod control_tests {
    use super::*;

    fn pass(ledger: &[(&str, &[&str])], b_side: &[(&str, &str, &str)]) -> DifferPass {
        DifferPass {
            agreements: 0,
            completeness: 0,
            soundness: 0,
            unsupported: 0,
            forward_pins: 0,
            divergences: 0,
            entries: 0,
            a_run: 0,
            b_run: 0,
            both_run: 0,
            ledger: ledger
                .iter()
                .map(|(f, cs)| {
                    (
                        (*f).to_string(),
                        cs.iter().map(|c| (*c).to_string()).collect(),
                    )
                })
                .collect(),
            b_side: b_side
                .iter()
                .map(|(f, v, s)| ((*f).to_string(), ((*v).to_string(), (*s).to_string())))
                .collect(),
        }
    }

    #[test]
    fn an_interpreter_that_changed_nothing_moves_no_count() {
        let l: &[(&str, &[&str])] = &[("a.lu", &["agreement"]), ("b.lu", &["Verdict"])];
        let b = &[("a.lu", "exit(0)", "aa"), ("b.lu", "fail(E0005)", "")];
        let (moved, below) = control_diff(&pass(l, b), &pass(l, b));
        assert!(moved.is_empty(), "{moved:?}");
        assert!(below.is_empty(), "{below:?}");
    }

    /// r14's own shape: a divergence closes, and a conservatism-ledger
    /// entry becomes an agreement. Both are counts that moved.
    #[test]
    fn a_closed_divergence_and_a_widened_subset_are_both_moves() {
        let control: &[(&str, &[&str])] = &[
            ("else_chain.lu", &["Verdict"]),
            ("byte_view_lend.lu", &["unsupported"]),
            ("cast_float_nan_trap.lu", &["SOUNDNESS"]),
        ];
        let measured: &[(&str, &[&str])] = &[
            ("else_chain.lu", &["agreement"]),
            ("byte_view_lend.lu", &["agreement"]),
            ("cast_float_nan_trap.lu", &["SOUNDNESS"]),
        ];
        let (moved, _) = control_diff(&pass(control, &[]), &pass(measured, &[]));
        assert_eq!(moved.len(), 2, "{moved:?}");
        let names: Vec<&str> = moved.iter().map(|(f, _, _)| f.as_str()).collect();
        assert!(names.contains(&"else_chain.lu") && names.contains(&"byte_view_lend.lu"));
        assert_eq!(moved[1].1, "Verdict");
        assert_eq!(moved[1].2, "agreement");
    }

    /// The r13 finding the whole issue is named for: an interpreter can
    /// change what it PRINTS on an unseeded file and move no count at
    /// all. A control that only diffed counts would report "nothing
    /// happened" and be wrong.
    #[test]
    fn a_move_below_the_ledger_reaches_no_count_and_is_still_reported() {
        let l: &[(&str, &[&str])] = &[("chan_closed_row.lu", &["agreement"])];
        let c = pass(l, &[("chan_closed_row.lu", "exit(0)", "15802816aa")]);
        let m = pass(l, &[("chan_closed_row.lu", "exit(0)", "5413b635bb")]);
        let (moved, below) = control_diff(&c, &m);
        assert!(moved.is_empty(), "no count moved: {moved:?}");
        assert_eq!(below.len(), 1, "{below:?}");
        assert_eq!(below[0].0, "chan_closed_row.lu");
        assert!(below[0].1.starts_with("stdout sha 15802816"), "{below:?}");
    }

    /// r15's finding: a `fail`-pinned file is a completeness note whatever
    /// the interpreter answers, so an interpreter that stops RUNNING the
    /// program and starts refusing it by the pinned code (lupin 0.1.30 ->
    /// 0.1.31 on wolf-interp#82's `tail_declared_str.lu`) moves no count. The
    /// verdict move is reported below the ledger, by name, `was -> now`.
    #[test]
    fn a_b_verdict_move_inside_an_unchanged_class_is_reported() {
        let l: &[(&str, &[&str])] = &[("tail_declared_str.lu", &["Completeness"])];
        let c = pass(l, &[("tail_declared_str.lu", "exit(0)", "e3b0c442")]);
        let m = pass(l, &[("tail_declared_str.lu", "fail(E0401)", "")]);
        let (moved, below) = control_diff(&c, &m);
        assert!(moved.is_empty(), "no count moved: {moved:?}");
        assert_eq!(below.len(), 1, "{below:?}");
        assert_eq!(
            below[0],
            (
                "tail_declared_str.lu".into(),
                "exit(0)".into(),
                "fail(E0401)".into()
            )
        );
    }

    /// A file whose class moved has its bytes reported once, with the
    /// class move — not a second time as a phantom below-ledger finding.
    #[test]
    fn a_class_move_is_not_double_counted_below_the_ledger() {
        let c = pass(
            &[("list_pop_empty.lu", &["SOUNDNESS"])],
            &[("list_pop_empty.lu", "trap(bounds)", "337b794c")],
        );
        let m = pass(
            &[("list_pop_empty.lu", &["agreement"])],
            &[("list_pop_empty.lu", "exit(0)", "5b118371")],
        );
        let (moved, below) = control_diff(&c, &m);
        assert_eq!(moved.len(), 1);
        assert!(below.is_empty(), "{below:?}");
    }

    /// A plain binary is passed straight through; only an archive is
    /// unpacked, and a control that cannot be unpacked REFUSES rather
    /// than quietly measuring nothing.
    #[test]
    fn a_control_may_be_a_binary_or_an_archive() {
        let (cmd, tmp) = control_binary("/usr/local/bin/lupin").expect("a bare path is a command");
        assert_eq!(cmd, "/usr/local/bin/lupin");
        assert!(tmp.is_none(), "a binary needs no temp dir");
        let err = control_binary("/nope/lupin-0.1.29-x86_64-unknown-linux-gnu.tar.gz")
            .expect_err("a missing archive is a refusal, not an empty measurement");
        assert!(err.contains("could not unpack"), "{err}");
    }
}
