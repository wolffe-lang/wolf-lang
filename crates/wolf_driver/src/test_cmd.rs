//! `wolf test` — the built-in test framework, v0 (s39; D34's single
//! binary, one test story for every wolf codebase).
//!
//! # Discovery (the D34 shape, v0 slice)
//!
//! Black-box `*_test.lu` files: `wolf test [paths…]` walks each
//! directory for files ending `_test.lu` (a file argument is taken
//! as-is) — no registration, no life-before-main (D32). Inside a test
//! file, every top-level zero-parameter `fn test_*` is one test, run
//! in **declaration order**, each in a fresh checked machine by default.
//! `--native`/`--release` select a compiled executable per test function;
//! no state survives between tests on either path. A test file
//! with no `test_*` functions but a `main` runs black-box as one test
//! named `main`. In-language `test "name" { … }` blocks are the
//! contract's other half; they need grammar and land with the
//! colocated-test slice — recorded as an s39 delta, not silently
//! dropped.
//!
//! # Verdicts and exit discipline
//!
//! A test passes iff its checked execution exits 0 (a unit return is
//! exit 0; `assert` failure is `trap(assert)`; an error row escaping
//! is the documented D30 process outcome, exit 1). Anything the
//! checked machine refuses is reported **unsupported** — the
//! conservatism ledger; an unsupported test fails the run, because a
//! green run must mean every discovered test actually ran and passed.
//! Exit codes: 0 all pass, 1 any failure/unsupported/compile error,
//! 2 usage or environment.
//!
//! # Warnings (s67)
//!
//! Test files compile under the same warning machinery as `wolf
//! build`: source `#[allow]` regions, the manifest `lints` table, and
//! the CLI `--allow/--warn/--deny/--deny-warnings` flags. Surviving
//! warnings render on stderr even when every test passes; a
//! deny-promoted warning is a compile error and fails the run.
//!
//! # The determinism surface (X12, decided in s36 — spec/07 §5)
//!
//! - `--schedules=N` explores: each test runs N times under seeds
//!   split from a printed root seed; a verdict that varies across
//!   runs is a finding (FAILED, schedule divergence), and every
//!   failing run prints its seed and a copy-pasteable `--replay=`
//!   line.
//! - `--replay=<seed | w1-token | ev:stream>` is the one reproduction
//!   verb — it accepts every schedule spelling (`[sched.seed]`).
//!   Its SCOPE on the native lane (s74, #65): a decimal seed reaches
//!   `wolf_rt`'s scheduler PRNG — steal victims, `select` tie-breaks —
//!   and cross-task arrival order on the real worker pool is not
//!   derived from it. `[sched.stable]` states byte-identical replay
//!   over a recorded *decision stream*, which only the det engine's
//!   `w1-`/`ev:` forms carry, and the native lane does not emit one
//!   yet. So a native divergence's replay line is MEASURED before it
//!   is printed ([`native_replay_scope`]): the line either reports a
//!   confirmed reproduction or says what the seed does not pin. The
//!   flag never claims a reproduction it has not observed.
//! - `--chaos` is parked with its owner named (the c07 closeout; the
//!   injection engine lands on the s35 submit/deliver seams) and
//!   refuses loudly until then.
//!
//! Honesty note (s73 updates the s39 posture): under `--schedules`
//! and decimal `--replay`, MAIN-SHAPED tests compile natively and run
//! per seed with `WOLF_SCHED_SEED` set — the seed genuinely reaches
//! the runtime scheduler's PRNG (X12 end to end). In that default mode,
//! `test_*` fns execute on the checked machine (serial, seed-blind).
//! Explicit `--native`/`--release` run each function on a compiled tier,
//! without schedule exploration; packed `w1-`/`ev:` replays still await
//! the det-engine runtime build.
//!
//! # Machine output (`--json`, wolf-test/0)
//!
//! One JSON object per line on stdout (stderr keeps the rich human
//! diagnostics). Schema `wolf-test/0` — versioned from day one,
//! documented in `docs/test-json.md`, conformance-tested in
//! `tests/test_cmd.rs`; D36 stability fossilizes at s51, and any
//! change before that bumps the version. Events: `suite` (one per
//! test file), `test` (one per test), `summary` (exactly one, last).

use std::path::PathBuf;

use wolf_diag::lint::{Level, LintLevels};
use wolf_diag::{Diagnostic, RenderOptions, Sources};
use wolf_mem::ubcheck::{self, BudgetLimits, Echo, RunOpts, Verdict};

use crate::checked_budget;

/// One test's outcome.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Status {
    Pass,
    Fail,
    /// The compiler rejected the file — it never ran (#157, s169).
    /// Distinct from `Fail`, which means a test RAN and found
    /// something. A DOCTEST that does not compile is still `Fail`, and
    /// the difference is not an inconsistency: compiling is what a
    /// doctest asserts, and it is only a precondition for a test file.
    Rejected,
    /// The checked machine refused (conservatism ledger) — counted
    /// against a green run, reported with the construct named.
    Unsupported,
}

impl Status {
    fn as_str(self) -> &'static str {
        match self {
            Status::Pass => "pass",
            Status::Fail => "fail",
            Status::Rejected => "rejected",
            Status::Unsupported => "unsupported",
        }
    }
}

/// Assertion details are additive failure data; passing events stay identical.
struct Assertion {
    message: Option<String>,
    site: Option<String>,
    left: Option<String>,
    right: Option<String>,
}

impl Assertion {
    fn from_outcome(out: &ubcheck::RunOutcome, sources: &Sources, detail: &str) -> Option<Self> {
        if !detail.contains("trap(assert)") {
            return None;
        }
        let mut result = Self {
            message: None,
            site: None,
            left: None,
            right: None,
        };
        if let Verdict::Trap(t) = &out.verdict {
            result.message = t.message.clone();
            if let Some((left, right)) = &t.compared {
                result.left = Some(left.clone());
                result.right = Some(right.clone());
            }
            if let (Some(file), Some((line, col))) = (
                sources.file_name(t.span.file),
                sources.line_col(t.span.file, t.span.lo),
            ) {
                result.site = Some(format!("{file}:{line}:{col}"));
            }
        } else {
            if !out
                .stderr
                .lines()
                .any(|line| line.ends_with("wolf-trap: assert"))
            {
                return None;
            }
            for line in out.stderr.lines() {
                if let Some(site) = line.strip_prefix("  at ") {
                    result.site = Some(site.to_string());
                }
                for (tag, dest) in [
                    (0, &mut result.message),
                    (1, &mut result.left),
                    (2, &mut result.right),
                ] {
                    if let Some(hex) = line.strip_prefix(&format!("wolf-assert-{tag}: ")) {
                        let decoded: Option<Vec<u8>> = hex
                            .as_bytes()
                            .chunks(2)
                            .map(|p| {
                                if p.len() != 2 {
                                    return None;
                                }
                                Some(
                                    (char::from(p[0]).to_digit(16)? * 16
                                        + char::from(p[1]).to_digit(16)?)
                                        as u8,
                                )
                            })
                            .collect();
                        *dest = decoded.and_then(|b| String::from_utf8(b).ok());
                    }
                }
            }
        }
        Some(result)
    }

    fn json(&self) -> serde_json::Value {
        serde_json::json!({"message": self.message, "site": self.site, "left": self.left, "right": self.right})
    }

    fn print(&self) {
        if let Some(site) = &self.site {
            println!("  at {site}");
        }
        for (label, value) in [
            ("message", &self.message),
            ("left", &self.left),
            ("right", &self.right),
        ] {
            if let Some(value) = value {
                for (i, line) in value.split('\n').enumerate() {
                    if i == 0 {
                        println!("  {label}: {line}");
                    } else {
                        println!("    {line}");
                    }
                }
            }
        }
    }
}

struct Tally {
    passed: usize,
    failed: usize,
    /// Files the compiler REJECTED — they never ran (#157, s169).
    ///
    /// "your test found a bug" and "your module does not build" are
    /// different facts and `wolf test` spelled both `FAILED (does not
    /// compile)` in one column, so a reader scanning the summary line
    /// could not tell a red suite from a broken one. wolf-book's ch18
    /// ledger carried the row through three pins. This is the same
    /// distinction `[conf.exit]` rules at the process level, made at
    /// the report level.
    rejected: usize,
    unsupported: usize,
    filtered_out: usize,
    /// s170 (wolf-lang#159's X12 row): tests that actually ran more
    /// than one seeded schedule, and tests that did not. Under
    /// `--schedules=N` the second number is the one the reader needs:
    /// a test that never explored has no schedule to replay, and the
    /// tool used to promise one anyway.
    explored: usize,
    unexplored: usize,
    /// s250 (wolf-lang#817): PASSED tests whose verdict is a native
    /// run's, because the checked machine refused them — green, but not
    /// checked. Counted beside `passed` and never against the run: the
    /// fallback is reporting, not a new failure (`--no-native-fallback`
    /// is the suite that wants the checked machine or nothing).
    native: usize,
}

pub fn test_cmd(args: &[String]) {
    let fail = |msg: &str| -> ! {
        eprintln!("wolf test: {msg}");
        std::process::exit(2);
    };
    let (args, std_root) = match crate::take_std_root(args).and_then(|(a, f)| {
        let root = crate::effective_std_root(f)?;
        Ok((a, root))
    }) {
        Ok(v) => v,
        Err(e) => fail(&e),
    };
    let mut status = crate::status::Options::command("test");
    let mut filter: Option<String> = None;
    let mut fail_fast = false;
    let mut list = false;
    let mut json = false;
    // s53: doctests run by default; `--no-doc` skips them, `--doc` runs
    // only them.
    let mut no_doc = false;
    let mut only_doc = false;
    let mut schedules: Option<u32> = None;
    let mut replay: Option<String> = None;
    // s250 (wolf-lang#810): the tests' own output shown as it runs.
    let mut nocapture = false;
    // s250 (wolf-lang#817): a `main` the checked machine refuses fails
    // (`unsupported`) instead of running natively.
    let mut no_native_fallback = false;
    let mut compiled_tier = None;
    let mut budget_flags = checked_budget::Flags::default();
    let mut lints = LintLevels::new();
    // #75, s169: `wolf test` honours `--error-limit`. `build` and `run`
    // have capped their reports since s63 and this surface did not, so
    // one wrecked test module could scroll the cap off the terminal
    // that `--error-limit` exists to protect.
    let mut error_limit = crate::DEFAULT_ERROR_LIMIT;
    let mut paths: Vec<String> = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        if status.flag(a).unwrap_or_else(|e| fail(&e)) {
            // Compiler reporter options, not test execution options.
        } else if let Some(v) = a.strip_prefix("--filter=") {
            filter = Some(v.to_string());
        } else if a == "--filter" {
            i += 1;
            match args.get(i) {
                Some(v) => filter = Some(v.clone()),
                None => fail("--filter needs a substring"),
            }
        } else if a == "--fail-fast" {
            fail_fast = true;
        } else if a == "--list" {
            list = true;
        } else if a == "--json" {
            json = true;
        } else if a == "--nocapture" {
            nocapture = true;
        } else if budget_flags.take(a).unwrap_or_else(|e| fail(&e)) {
            // Parsed the checked run's limits.
        } else if a == "--native" || a == "--release" {
            let release = a == "--release";
            if compiled_tier.is_some_and(|previous| previous != release) {
                fail("--native and --release are exclusive");
            }
            compiled_tier = Some(release);
        } else if a == "--no-native-fallback" {
            no_native_fallback = true;
        } else if a == "--no-doc" {
            no_doc = true;
        } else if a == "--doc" {
            only_doc = true;
        } else if a == "--deny-warnings" {
            lints.deny_warnings();
        } else if let Some(v) = a.strip_prefix("--error-limit=") {
            match v.parse::<usize>() {
                Ok(n) => error_limit = n,
                Err(_) => fail("--error-limit needs a count (0 for no limit)"),
            }
        } else if let Some((flag, level)) = match a.as_str() {
            "--allow" => Some(("--allow", Level::Allow)),
            "--warn" => Some(("--warn", Level::Warn)),
            "--deny" => Some(("--deny", Level::Deny)),
            _ => None,
        } {
            i += 1;
            match args.get(i) {
                Some(v) => lints.set(crate::parse_lint_selector("test", flag, v), level),
                None => fail(&format!(
                    "{flag} needs a lint selector (W####, W##xx, warnings)"
                )),
            }
        } else if let Some((flag, level, v)) = a
            .strip_prefix("--allow=")
            .map(|v| ("--allow", Level::Allow, v))
            .or_else(|| {
                a.strip_prefix("--warn=")
                    .map(|v| ("--warn", Level::Warn, v))
            })
            .or_else(|| {
                a.strip_prefix("--deny=")
                    .map(|v| ("--deny", Level::Deny, v))
            })
        {
            lints.set(crate::parse_lint_selector("test", flag, v), level);
        } else if let Some(v) = a.strip_prefix("--schedules=") {
            match v.parse::<u32>() {
                Ok(n) if n > 0 => schedules = Some(n),
                _ => fail("--schedules needs a positive count (--schedules=N)"),
            }
        } else if let Some(v) = a.strip_prefix("--replay=") {
            if parse_schedule_spec(v).is_none() {
                fail(&format!(
                    "`--replay={v}` is not a schedule: expected a decimal seed, \
                     a `w1-` schedule token, or an explicit `ev:c0,c1,…` \
                     decision stream (spec/07 [sched.seed])"
                ));
            }
            replay = Some(v.to_string());
        } else if a == "--chaos" {
            // Decided name, parked engine (spec/07 [sched.flags]): the
            // injection seams are named (io.arrive delay/reorder in the
            // simulated reactor, proc.kill injection, s35 short
            // reads/errors); the c07 closeout owns the handoff.
            eprintln!(
                "wolf test: `--chaos` is named and reserved (X12/D23, spec/07 \
                 §5) — seeded fault injection at the io.arrive/proc.kill/s35 \
                 submit-deliver seams. The injection engine is a c07-closeout \
                 handoff and has not landed; chaos runs will be replayable by \
                 the same `--replay=` mechanism when it does."
            );
            std::process::exit(2);
        } else if a.starts_with('-') {
            fail(&format!(
                "unknown flag `{a}` (usage: wolf test [<dir>|<file.lu>]… \
                 [--filter=SUBSTR] [--fail-fast] [--list] [--json] [--nocapture] \
                 [--no-native-fallback] [--native|--release] [--schedules=N] \
                 [--replay=<seed|w1-token|ev:stream>] [--chaos] \
                 [--allow|--warn|--deny <sel>] [--deny-warnings] [--std-root <dir>])"
            ));
        } else {
            paths.push(a.clone());
        }
        i += 1;
    }
    if paths.is_empty() {
        paths.push(".".to_string());
    }
    if budget_flags.specified() && compiled_tier.is_some() {
        fail("--steps and --alloc require the checked machine");
    }
    if compiled_tier.is_some() && (schedules.is_some() || replay.is_some() || no_native_fallback) {
        fail(
            "--native/--release select a compiled tier; do not combine with --schedules, --replay or --no-native-fallback",
        );
    }
    if schedules.is_some() && replay.is_some() {
        fail("--schedules and --replay are exclusive: explore first, then replay a finding");
    }
    // Root seed: `WOLF_SCHED_SEED` pins it (CI reproducibility); else
    // time-derived — every derived per-test seed is printed on
    // failure, so any finding is reproducible regardless.
    let root_seed: u64 = std::env::var("WOLF_SCHED_SEED")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or_else(|| {
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos() as u64)
                .unwrap_or(0x5EED)
        });
    if let Some(n) = schedules {
        // s170 (wolf-lang#159, the X12 row): this line used to close
        // with "reproduce any run with --replay=SEED" — a promise made
        // before a single schedule had been explored, and false for
        // every test the checked machine refuses. The replay line now
        // appears only on runs that WERE explored, where it is
        // measured, and the summary says how many were not.
        eprintln!("wolf test: exploring {n} schedule(s) per test (root seed {root_seed})");
    }
    if let Some(spec) = &replay {
        eprintln!("wolf test: replaying schedule `{spec}`");
        // The scope, said once and up front (s74, #65): a decimal seed
        // on a main-shaped test drives the REAL runtime, where it pins
        // the scheduler PRNG and not cross-task arrival order.
        if spec.parse::<u64>().is_ok() {
            eprintln!(
                "wolf test: a decimal seed pins the runtime's scheduler PRNG (steal \
                 victims, `select` tie-breaks); cross-task arrival order on the worker \
                 pool is not seed-derived, so a divergence that came from arrival order \
                 may not come back ([sched.seed])"
            );
        }
    }

    if no_doc && only_doc {
        fail("--doc and --no-doc are exclusive: one says only doctests, the other says none");
    }
    // s250 (wolf-lang#810): every checked run here is a test's. Under
    // `--nocapture` its output is echoed as it is written — to stdout and
    // stderr as the program chose, or both to stderr under `--json`,
    // whose stdout is the event stream — and `os_exe()` refuses by name
    // on the checked machine (`[os.proc.exe]`), so a `main` test that
    // re-spawns itself runs natively, where `os_exe()` is its own binary.
    let echo = match (nocapture, json) {
        (false, _) => Echo::Off,
        (true, false) => Echo::Split,
        (true, true) => Echo::Stderr,
    };
    let opts = RunOpts {
        echo,
        under_test: true,
        ..RunOpts::default()
    };

    crate::status::set_test_options(status.clone());
    // ---- discovery: `*_test.lu` files, sorted (deterministic order) --
    let mut files: Vec<PathBuf> = Vec::new();
    for p in &paths {
        if only_doc {
            break;
        }
        let path = PathBuf::from(p);
        if path.is_dir() {
            let mut all = Vec::new();
            crate::collect_lu(&path, &mut all);
            files.extend(all.into_iter().filter(|f| {
                f.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.ends_with("_test.lu"))
            }));
        } else if path.is_file() {
            files.push(path);
        } else {
            fail(&format!("no such file or directory: {p}"));
        }
    }
    files.sort();
    files.dedup();

    let mut tally = Tally {
        passed: 0,
        failed: 0,
        rejected: 0,
        unsupported: 0,
        filtered_out: 0,
        explored: 0,
        unexplored: 0,
        native: 0,
    };
    let emit = |v: serde_json::Value| {
        println!("{v}");
    };
    let mut stopped_early = false;

    'files: for file in &files {
        let display = file.display().to_string().replace('\\', "/");
        let mut compilation = crate::status::Reporter::start(&status, "checked")
            .unwrap_or_else(|e| fail(&format!("build status: {e}")));
        let mut phase_progress = wolf_span::progress::span("package", &display, "load+resolve", "");
        let mut sm = wolf_span::SourceMap::new();
        let mut sources = Sources::new();
        let res =
            match crate::resolve_from_entry(file, &mut sm, &mut sources, std_root.as_deref(), None)
            {
                Ok(r) => r,
                Err(e) => fail(&e),
            };
        // The s67 gate, build's posture exactly: allow regions +
        // manifest + CLI levels; errors (original or deny-promoted)
        // render and fail the file.
        let scan = wolf_sema::scan_allows(&res.package);
        let levels = match crate::effective_lints(file, &lints) {
            Ok(l) => l,
            Err(e) => fail(&e),
        };
        let render = |sources: &Sources, diags: &[Diagnostic]| {
            eprint!(
                "{}",
                crate::report_capped(sources, diags, error_limit, RenderOptions::default())
            );
        };
        let has_errors =
            |ds: &[Diagnostic]| ds.iter().any(|d| d.severity == wolf_diag::Severity::Error);
        let mut pending: Vec<Diagnostic> = Vec::new();
        // `last`: the mem rung. Before it a deny-promoted W1002 does
        // not reject the file (s185, wolf-lang#469,
        // `wolf_diag::waits_for_mem`): the refusal that retires it may
        // come from a later rung.
        let gate = |pending: &mut Vec<Diagnostic>,
                    sources: &Sources,
                    diags: Vec<Diagnostic>,
                    last: bool|
         -> bool {
            pending.extend(wolf_diag::lint::apply(&levels, &scan.allows, diags));
            wolf_diag::suppress_mode_shadowed(pending);
            let stop = if last {
                has_errors(pending)
            } else {
                wolf_diag::stops_early(pending)
            };
            if stop {
                wolf_diag::sort_diagnostics(pending);
                render(sources, pending);
            }
            stop
        };
        // A file the compiler rejected is REJECTED, never FAILED
        // (#157, s169): it never ran, so it found nothing, so it is not
        // a failing test. The diagnostics above the line already said
        // so unambiguously; this is the summary line catching up.
        let file_rejected = |tally: &mut Tally, detail: &str| {
            tally.rejected += 1;
            if json {
                emit(serde_json::json!({
                    "schema": "wolf-test/0", "event": "test", "file": display,
                    "name": "<file>", "status": "rejected", "detail": detail,
                }));
            } else {
                println!("test {display} ... REJECTED ({detail})");
            }
        };
        let mut resolve_diags = res.diagnostics.clone();
        resolve_diags.extend(scan.diagnostics.iter().cloned());
        if gate(&mut pending, &sources, resolve_diags, false) {
            file_rejected(&mut tally, "does not compile");
            if fail_fast {
                stopped_early = true;
                break 'files;
            }
            continue;
        }
        drop(phase_progress);
        phase_progress = wolf_span::progress::span("package", &display, "typecheck", "");
        let tc = wolf_sema::typecheck_package(&res);
        if let Some(nyc) = tc.not_yet.first() {
            // A promoted W1002 still waiting rejects the file, as it
            // did before #469's deferral.
            if gate(&mut pending, &sources, Vec::new(), true) {
                file_rejected(&mut tally, "does not compile");
                if fail_fast {
                    stopped_early = true;
                    break 'files;
                }
                continue;
            }
            report_file_unsupported(&mut tally, json, &display, nyc.construct);
            continue;
        }
        if gate(&mut pending, &sources, tc.diagnostics.clone(), false) {
            file_rejected(&mut tally, "does not compile");
            if fail_fast {
                stopped_early = true;
                break 'files;
            }
            continue;
        }
        drop(phase_progress);
        phase_progress = wolf_span::progress::span("package", &display, "mem", "");
        let mem = wolf_mem::check_package(&res.package, &tc);
        if let Some(nyc) = mem.not_yet.first() {
            // A promoted W1002 still waiting rejects the file, as it
            // did before #469's deferral.
            if gate(&mut pending, &sources, Vec::new(), true) {
                file_rejected(&mut tally, "does not compile");
                if fail_fast {
                    stopped_early = true;
                    break 'files;
                }
                continue;
            }
            report_file_unsupported(&mut tally, json, &display, nyc.construct);
            continue;
        }
        if gate(&mut pending, &sources, mem.diagnostics.clone(), true) {
            file_rejected(&mut tally, "does not compile");
            if fail_fast {
                stopped_early = true;
                break 'files;
            }
            continue;
        }
        // Surviving warnings render even when everything passes —
        // `wolf test` surfaces warnings, never swallows them (s67).
        if !pending.is_empty() {
            wolf_diag::sort_diagnostics(&mut pending);
            render(&sources, &pending);
        }

        drop(phase_progress);
        compilation
            .finish(true)
            .unwrap_or_else(|e| fail(&format!("timings: {e}")));
        // ---- the file's tests: `test_*` fns, else black-box main --
        // s248 (#799): the test file's own `test_*`, not the package's
        // first file's.
        let discovered = ubcheck::discover_tests(&res.package, file);
        let tests: Vec<(String, usize)> = if discovered.is_empty() {
            if ubcheck::has_main(&res.package) {
                vec![("main".to_string(), 0)]
            } else {
                if !json {
                    eprintln!(
                        "wolf test: {display}: no `test_*` functions and no `main` — \
                         nothing to run"
                    );
                }
                Vec::new()
            }
        } else {
            discovered
        };
        if json && !tests.is_empty() {
            emit(serde_json::json!({
                "schema": "wolf-test/0", "event": "suite",
                "file": display, "tests": tests.len(),
            }));
        }
        for (name, arity) in &tests {
            let qualified = format!("{display}::{name}");
            if let Some(f) = &filter
                && !qualified.contains(f.as_str())
            {
                tally.filtered_out += 1;
                continue;
            }
            if list {
                println!("{qualified}");
                continue;
            }
            // Per-test isolation: a fresh machine per test — no state
            // survives, no ordering coupling. Parallel execution is
            // the s32-task story and lands with the native test
            // harness; v0 is serial and deterministic.
            // Retain the original checked stop even when legacy main
            // fallback yields a native verdict. The existing status and
            // `native` reason stay untouched.
            let budget_stop = std::cell::Cell::new(None);
            let run_once = || match ubcheck::run_checked_with_limits(
                &res.package,
                &tc,
                budget_flags.limits,
                "",
                name,
                0,
                opts,
            ) {
                Ok(out) => {
                    let (status, detail) = match &out.verdict {
                        Verdict::Exit(0) => (Status::Pass, "exit(0)".to_string()),
                        Verdict::Exit(n) => (Status::Fail, format!("exit({n})")),
                        Verdict::Trap(t) => (Status::Fail, format!("trap({})", t.kind)),
                        Verdict::Ub(f) => {
                            // The D22 bar: a UB verdict renders its
                            // full E1401, not a one-liner.
                            let d = ubcheck::ub_diagnostic(f);
                            render(&sources, std::slice::from_ref(&d));
                            (Status::Fail, "ub(mem.ub)".to_string())
                        }
                    };
                    (status, detail, Some(out))
                }
                Err(refusal) => {
                    if let Some(stop) = refusal.budget
                        && budget_stop.get().is_none()
                    {
                        budget_stop.set(Some(*stop));
                    }
                    (
                        Status::Unsupported,
                        refusal.reason.construct.to_string(),
                        None,
                    )
                }
            };
            // s170 (wolf-lang#159's X12 row): how many DISTINCT SEEDED
            // schedules this test actually ran. Only the native lane
            // feeds a seed to the runtime's scheduler PRNG
            // ([sched.seed]); repeating a body on the checked machine
            // is serial and seed-blind, so it is repetition, not
            // exploration, and must not earn a replay line.
            let mut seeded_runs: usize = 0;
            // s250 (wolf-lang#817): why the checked machine refused a
            // `main` this verdict came from a native run in place of —
            // the row names it, the count counts it.
            let mut native: Option<String> = None;
            let (status, detail, out) = if *arity != 0 {
                (
                    Status::Unsupported,
                    "a test fn with parameters (only zero-parameter tests run)".to_string(),
                    None,
                )
            } else if let Some(release) = compiled_tier {
                match native_test_runs(file, std_root.as_deref(), &[None], echo, release, name) {
                    Ok(runs) => {
                        let (_, status, detail, stdout, stderr) =
                            runs.into_iter().next().expect("one compiled test");
                        let tier = if release { "release" } else { "native" };
                        (
                            status,
                            format!("{detail} [{tier}]"),
                            Some(ubcheck::RunOutcome {
                                verdict: Verdict::Exit(0),
                                stdout,
                                stderr,
                            }),
                        )
                    }
                    Err((status, detail)) => (status, detail, None),
                }
            } else if name == "main"
                && (schedules.is_some()
                    || replay
                        .as_deref()
                        .and_then(|s| s.parse::<u64>().ok())
                        .is_some())
            {
                // s73 — the native schedule lane: a main-shaped test
                // explores/replays on the REAL runtime, each run's
                // seed in `WOLF_SCHED_SEED` (X12 end to end). The
                // packed `w1-`/`ev:` forms still need the det-engine
                // harness (they fall through to the checked machine's
                // honest note).
                let seeds: Vec<Option<u64>> = match (schedules, &replay) {
                    (Some(n), _) => (0..u64::from(n))
                        .map(|k| Some(derive_seed(root_seed, &qualified, k)))
                        .collect(),
                    (None, Some(spec)) => {
                        vec![Some(spec.parse::<u64>().expect("checked decimal"))]
                    }
                    _ => unreachable!("guard requires schedules or a decimal replay"),
                };
                match native_schedule_runs(file, std_root.as_deref(), &seeds, echo) {
                    Err((s, d)) => (s, d, None),
                    Ok(runs) => {
                        seeded_runs = runs.iter().filter(|r| r.0.is_some()).count();
                        let (seed0, s0, d0) =
                            (runs[0].0.unwrap_or(0), runs[0].1, runs[0].2.clone());
                        let divergence = runs
                            .iter()
                            .find(|(_, s, d, _, _)| *s != s0 || *d != d0)
                            .map(|(seed, _, d, _, _)| (seed.unwrap_or(0), d.clone()));
                        let mk_out = |r: &(Option<u64>, Status, String, String, String)| {
                            Some(ubcheck::RunOutcome {
                                verdict: Verdict::Exit(0),
                                stdout: r.3.clone(),
                                stderr: r.4.clone(),
                            })
                        };
                        match divergence {
                            Some((seed_div, d_div)) => (
                                Status::Fail,
                                format!(
                                    "schedule divergence: seed {seed0} → {d0}, seed \
                                     {seed_div} → {d_div} — replay: wolf test \
                                     --replay={seed_div} {display}{}",
                                    native_replay_scope(
                                        file,
                                        std_root.as_deref(),
                                        seed_div,
                                        &d_div,
                                    )
                                ),
                                runs.iter()
                                    .find(|(sd, ..)| sd.unwrap_or(0) == seed_div)
                                    .and_then(mk_out),
                            ),
                            None => {
                                let nn = runs.len();
                                let detail = if s0 == Status::Pass {
                                    format!("{d0} [native, {nn} schedule(s)]")
                                } else {
                                    format!(
                                        "{d0} [native, {nn} schedule(s); replay: wolf test \
                                         --replay={seed0} {display}]"
                                    )
                                };
                                (s0, detail, mk_out(&runs[0]))
                            }
                        }
                    }
                }
            } else if let Some(n) = schedules {
                // s170 (wolf-lang#159's X12 row): repetition on the
                // CHECKED machine, which is serial and seed-blind —
                // the derived seed never reaches a scheduler, because
                // there is no scheduler here ([sched.seed]). N runs
                // are one run N times. Verdict stability across them
                // is still worth asserting (a nondeterministic checked
                // verdict is a bug in the checked machine), so the
                // loop stays; what goes is the word "schedule" and
                // the `--replay=` line, both of which promised a
                // reproduction of something that was never varied.
                let mut runs: Vec<(Status, String, Option<_>)> = Vec::new();
                for _ in 0..u64::from(n) {
                    let (s, d, o) = run_once();
                    runs.push((s, d, o));
                }
                let (s0, d0) = (runs[0].0, runs[0].1.clone());
                let divergence = runs
                    .iter()
                    .find(|(s, d, _)| *s != s0 || *d != d0)
                    .map(|(_, d, _)| d.clone());
                match divergence {
                    Some(d_div) => (
                        Status::Fail,
                        format!(
                            "verdict varies across identical runs: {d0} then {d_div} \
                             — the checked machine is serial and seed-blind, so this \
                             is nondeterminism in the checker, not a schedule"
                        ),
                        runs.pop().and_then(|(_, _, o)| o),
                    ),
                    None => (
                        s0,
                        format!("{d0} [{n} run(s), seed-blind: the checked machine]"),
                        runs.swap_remove(0).2,
                    ),
                }
            } else {
                // s73: a main-shaped test the checked machine refuses
                // (it was concurrency until s226 retired C1; today a
                // construct outside its surface, or a budget) falls back
                // to one native black-box run — the conservatism ledger
                // stays for `test_*` fns, but a runnable program runs.
                // s250 (wolf-lang#817): and says so. Until s250 the only
                // trace was `[native]` in `--json`'s detail, and yw02
                // read `ok` for ten files of twenty the checked machine
                // never finished; the row now names the refusal, the
                // summary counts it, and `--no-native-fallback` makes it
                // the failure it is for a suite that wants the checked
                // machine or nothing.
                let r = run_once();
                if r.0 == Status::Unsupported && name == "main" && no_native_fallback {
                    (
                        Status::Unsupported,
                        format!("{} — no native fallback (--no-native-fallback)", r.1),
                        None,
                    )
                } else if r.0 == Status::Unsupported && name == "main" {
                    let reason = r.1;
                    if nocapture {
                        eprintln!(
                            "wolf test: {qualified}: the checked machine refused it ({reason}); \
                             running it natively"
                        );
                    }
                    let ran = native_schedule_runs(file, std_root.as_deref(), &[None], echo);
                    native = Some(reason);
                    match ran {
                        Ok(runs) => {
                            let (_, s, d, stdout, stderr) = runs.into_iter().next().expect("one");
                            (
                                s,
                                format!("{d} [native]"),
                                Some(ubcheck::RunOutcome {
                                    verdict: Verdict::Exit(0),
                                    stdout,
                                    stderr,
                                }),
                            )
                        }
                        Err((s, d)) => (s, format!("{d} [native]"), None),
                    }
                } else {
                    r
                }
            };
            match status {
                Status::Pass => tally.passed += 1,
                Status::Fail => tally.failed += 1,
                Status::Rejected => tally.rejected += 1,
                Status::Unsupported => tally.unsupported += 1,
            }
            if status == Status::Pass && native.is_some() {
                tally.native += 1;
            }
            if schedules.is_some() {
                if seeded_runs > 1 {
                    tally.explored += 1;
                } else {
                    tally.unexplored += 1;
                }
            }
            let assertion = out
                .as_ref()
                .and_then(|out| Assertion::from_outcome(out, &sources, &detail));
            let budget_report = budget_stop
                .get()
                .map(|stop| checked_budget::report(stop, &sources));
            if let Some(report) = &budget_report {
                eprintln!(
                    "wolf test: {qualified}: checked run stopped — {}",
                    report.message
                );
            }
            if json {
                let mut ev = serde_json::json!({
                    "schema": "wolf-test/0", "event": "test", "file": display,
                    "name": name, "status": status.as_str(), "detail": detail,
                });
                if let Some(report) = budget_report {
                    ev["x-checked-budget"] = report.record;
                }
                if let Some(assertion) = &assertion {
                    ev["assertion"] = assertion.json();
                }
                // s250 (wolf-lang#817): the refusal a native verdict
                // stands in for; `detail` keeps its `[native]` mark.
                if let Some(reason) = &native {
                    ev["native"] = serde_json::json!(reason);
                }
                // s250 (wolf-lang#810): under `--nocapture` every test
                // carries its output, a passing one too — the record a
                // lane counts its SKIP lines from (#571).
                if (status != Status::Pass || nocapture)
                    && let Some(out) = &out
                {
                    ev["stdout"] = serde_json::json!(out.stdout);
                    ev["stderr"] = serde_json::json!(out.stderr);
                }
                emit(ev);
            } else {
                // s250 (wolf-lang#817): a native verdict says why the
                // checked machine did not give it.
                let detail = match &native {
                    Some(reason) if detail.contains("[native]") => {
                        detail.replacen("[native]", &format!("[native: {reason}]"), 1)
                    }
                    Some(reason) => format!("{detail} [native: {reason}]"),
                    None => detail,
                };
                match status {
                    Status::Pass if native.is_some() => {
                        let mark = detail
                            .find("[native")
                            .map(|i| &detail[i..])
                            .unwrap_or("[native]");
                        println!("test {qualified} ... ok {mark}")
                    }
                    Status::Pass => println!("test {qualified} ... ok"),
                    Status::Fail => println!("test {qualified} ... FAILED ({detail})"),
                    Status::Rejected => println!("test {qualified} ... REJECTED ({detail})"),
                    Status::Unsupported => {
                        println!("test {qualified} ... unsupported ({detail})")
                    }
                }
                if let Some(assertion) = &assertion {
                    assertion.print();
                }
                // Under `--nocapture` the output was shown as it ran.
                if status != Status::Pass
                    && !nocapture
                    && let Some(out) = &out
                {
                    for line in out.stdout.lines() {
                        println!("  stdout: {line}");
                    }
                    let stderr = if assertion.is_some() && matches!(&out.verdict, Verdict::Exit(_))
                    {
                        // The native trap record is represented above. Retain
                        // the program's own stderr without echoing hex payloads.
                        out.stderr
                            .rsplit_once("wolf-trap: assert\n")
                            .map(|(before, _)| before)
                            .unwrap_or(&out.stderr)
                    } else {
                        &out.stderr
                    };
                    for line in stderr.lines() {
                        println!("  stderr: {line}");
                    }
                }
            }
            if status != Status::Pass && fail_fast {
                stopped_early = true;
                break 'files;
            }
        }
    }

    // ---- doctests (s53): fences in doc comments are tests, by default --
    //
    // A separate pass over EVERY `.lu` file the paths name (docs live in
    // source, not in `*_test.lu`), so a package's documentation is
    // verified by the same command that verifies its tests. `--no-doc`
    // opts out; `--doc` runs only this pass.
    if !no_doc {
        run_doctests(
            &paths,
            std_root.as_deref(),
            &filter,
            list,
            json,
            fail_fast,
            opts,
            budget_flags.limits,
            &mut tally,
            &mut stopped_early,
        );
    }

    if list {
        std::process::exit(0);
    }
    // A rejected file is not green, exactly as a failed or refused one
    // is not — the exit status is unchanged by the new column
    // ([conf.exit.test]: a test runner that produced a report with a
    // non-passing row exits 1).
    let ok = tally.failed == 0 && tally.rejected == 0 && tally.unsupported == 0;
    if json {
        let mut summary = serde_json::json!({
            "schema": "wolf-test/0", "event": "summary",
            "passed": tally.passed, "failed": tally.failed,
            "rejected": tally.rejected,
            "unsupported": tally.unsupported, "filtered_out": tally.filtered_out,
            "stopped_early": stopped_early,
            // s250 (wolf-lang#817): how many of `passed` ran natively.
            "native": tally.native,
        });
        if schedules.is_some() {
            summary["explored"] = tally.explored.into();
            summary["unexplored"] = tally.unexplored.into();
        }
        emit(summary);
    } else {
        // s250 (wolf-lang#817): `N passed, M of them native` when any
        // passing verdict is a native run's; the line is unchanged when
        // none is.
        let passed = if tally.native > 0 {
            format!("{} passed, {} of them native", tally.passed, tally.native)
        } else {
            format!("{} passed", tally.passed)
        };
        println!(
            "wolf test: {passed}; {} failed; {} rejected; {} unsupported; {} filtered out{}",
            tally.failed,
            tally.rejected,
            tally.unsupported,
            tally.filtered_out,
            if stopped_early {
                " (stopped early: --fail-fast)"
            } else {
                ""
            }
        );
    }
    // s170 (wolf-lang#159's X12 row): "a tool should not print a
    // reproduction command for a run it cannot reproduce." It no
    // longer does — and the count is the other half, because silence
    // about the tests that never explored would read as though they
    // had. Only the seeded native lane counts as exploration
    // ([sched.seed]); a body the checked machine runs serially N
    // times ran once, N times.
    // s250 (wolf-lang#817): what a native pass is, said once. Reporting,
    // not a new failure: the exit status is the one the run had before.
    if tally.native > 0 && !json {
        eprintln!(
            "wolf test: {} passing test(s) ran natively because the checked machine refused \
             them (each row names the refusal): green on the native tier, not checked — \
             the exit status counts them as passes; --no-native-fallback makes such a test \
             fail as unsupported",
            tally.native
        );
    }
    if schedules.is_some() && tally.unexplored > 0 && !json {
        eprintln!(
            "wolf test: {} of {} test(s) explored under derived seeds; {} ran without one \
             and carry no replay line — a seed reaches the scheduler only on the native \
             lane ([sched.seed]), so there is nothing to reproduce for those",
            tally.explored,
            tally.explored + tally.unexplored,
            tally.unexplored
        );
    }
    std::process::exit(if ok { 0 } else { 1 });
}

/// The doctest pass (s53). Every `.lu` file under the given paths is
/// asked for its doc fences; each fence is one test, reported through
/// the same `wolf-test/0` records as any other test — a doctest that
/// fails fails the run, which is the whole covenant.
#[allow(clippy::too_many_arguments)]
fn run_doctests(
    paths: &[String],
    std_root: Option<&std::path::Path>,
    filter: &Option<String>,
    list: bool,
    json: bool,
    fail_fast: bool,
    opts: RunOpts,
    limits: BudgetLimits,
    tally: &mut Tally,
    stopped_early: &mut bool,
) {
    let mut files: Vec<PathBuf> = Vec::new();
    for p in paths {
        let path = PathBuf::from(p);
        if path.is_dir() {
            crate::collect_lu(&path, &mut files);
        } else if path.is_file() {
            files.push(path);
        }
    }
    files.sort();
    files.dedup();
    let scratch = crate::doctest_cmd::scratch_dir();
    let _ = std::fs::remove_dir_all(&scratch);
    for file in &files {
        let display = file.display().to_string().replace('\\', "/");
        // Cheap pre-filter: no fence, no work. Resolving a package per
        // source file is the expensive part, and most files have no
        // doc examples.
        let text = std::fs::read_to_string(file).unwrap_or_default();
        if !text.contains("```") {
            continue;
        }
        let (surface, doc_sources) = match crate::doctest_cmd::collect(file, std_root) {
            Ok(d) => d,
            Err(e) => {
                if !json {
                    eprintln!("wolf test: {display}: {e}");
                }
                continue;
            }
        };
        if surface.doctests.is_empty() {
            continue;
        }
        if json {
            emit_json(serde_json::json!({
                "schema": "wolf-test/0", "event": "suite",
                "file": display, "tests": surface.doctests.len(),
            }));
        }
        for dt in &surface.doctests {
            let qualified = format!("{display}::{} (doctest)", dt.name);
            if let Some(f) = filter
                && !qualified.contains(f.as_str())
            {
                tally.filtered_out += 1;
                continue;
            }
            if list {
                println!("{qualified}");
                continue;
            }
            let outcome = crate::doctest_cmd::run(
                dt,
                &surface,
                std_root,
                &scratch,
                opts,
                limits,
                &doc_sources,
            );
            match outcome.status() {
                "pass" => tally.passed += 1,
                "unsupported" => tally.unsupported += 1,
                "rejected" => tally.rejected += 1,
                _ => tally.failed += 1,
            }
            if json {
                let mut event = serde_json::json!({
                    "schema": "wolf-test/0", "event": "test", "file": display,
                    "name": format!("{} (doctest)", dt.name),
                    "status": outcome.status(), "detail": outcome.detail(),
                });
                if let Some(record) = outcome.budget() {
                    event["x-checked-budget"] = record.clone();
                }
                emit_json(event);
            } else {
                let word = match outcome.status() {
                    "pass" => "ok",
                    "unsupported" => "unsupported",
                    "rejected" => "REJECTED",
                    _ => "FAILED",
                };
                println!("doctest {qualified} ... {word} ({})", outcome.detail());
            }
            if outcome.status() != "pass" && fail_fast {
                *stopped_early = true;
                let _ = std::fs::remove_dir_all(&scratch);
                return;
            }
        }
    }
    let _ = std::fs::remove_dir_all(&scratch);
}

fn emit_json(v: serde_json::Value) {
    println!("{v}");
}

/// Validate a `--replay` schedule spec (spec/07 `[sched.seed]`):
/// decimal seed, `w1-` schedule token, or explicit `ev:` decision
/// stream. Validation only — the checked machine is seed-blind; the
/// native runtime consumes the spec when the native harness lands.
fn parse_schedule_spec(s: &str) -> Option<()> {
    if let Some(list) = s.strip_prefix("ev:") {
        let items: Vec<&str> = list.split(',').filter(|x| !x.is_empty()).collect();
        if items.is_empty() || items.iter().any(|x| x.trim().parse::<u32>().is_err()) {
            return None;
        }
        return Some(());
    }
    if s.starts_with("w1-") {
        // Token decode lives in the task layer, which shares the s28
        // linux-only campaign posture; off-linux the replay flags refuse
        // before this validator matters, so an invalid verdict here stays
        // honest rather than silently accepting an uncheckable token.
        #[cfg(target_os = "linux")]
        return wolf_rt::task::seed_spec::parse_token(s).map(|_| ());
        #[cfg(not(target_os = "linux"))]
        return None;
    }
    s.parse::<u64>().ok().map(|_| ())
}

/// How many times a native divergence's seed is re-run to see whether
/// the printed `--replay=` line actually reproduces it (s74, #65).
const NATIVE_REPLAY_PROBE: usize = 3;

/// Say what the printed `--replay=SEED` line is worth on the NATIVE
/// lane, having MEASURED it (s74, #65).
///
/// A decimal seed reaches `wolf_rt`'s scheduler PRNG — steal victims,
/// `select` tie-breaks — and nothing else. Cross-task arrival order on
/// the real worker pool is not seed-derived, so a divergence that came
/// from arrival order is not reproducible from the seed, and the flag
/// used to print the line anyway. `[sched.stable]`'s byte-identical
/// guarantee is stated over a *decision stream*, which only the det
/// engine's `w1-`/`ev:` recordings carry; the native lane has no such
/// recording yet (owner: the s36/s73 family, det-engine runtime build).
///
/// So: re-run the seed a few times. If the verdict comes back, the line
/// is confirmed and says so. If it does not, the line says what the
/// seed does and does not pin, and points at what reproduces instead.
/// Nothing here promises what it has not seen.
fn native_replay_scope(
    file: &std::path::Path,
    std_root: Option<&std::path::Path>,
    seed: u64,
    want: &str,
) -> String {
    let probe = vec![Some(seed); NATIVE_REPLAY_PROBE];
    let Ok(runs) = native_schedule_runs(file, std_root, &probe, Echo::Off) else {
        return String::new(); // the probe itself failed: claim nothing
    };
    let hits = runs.iter().filter(|(_, _, d, _, _)| d == want).count();
    if hits == runs.len() {
        return format!(" (replay confirmed: reproduced {hits}/{})", runs.len());
    }
    format!(
        " — NOTE: that replay reproduced this verdict {hits}/{} times. On the \
         native lane a decimal seed pins the runtime's scheduler PRNG (steal \
         victims, `select` tie-breaks), NOT cross-task arrival order on the \
         worker pool, so an arrival-order divergence is not reproducible from \
         the seed alone ([sched.seed]; byte-identical replay in [sched.stable] \
         is stated over a recorded decision stream, which the native lane does \
         not yet emit). Re-explore with --schedules=N, or make the property \
         schedule-independent — compare a sorted or hashed output rather than \
         an interleaving",
        runs.len()
    )
}

/// s73 — the native schedule lane (X12's promise, end to end): a
/// main-shaped test under `--schedules`/`--replay` compiles ONCE and
/// runs once per seed with `WOLF_SCHED_SEED` set, so every derived
/// seed genuinely reaches the runtime's scheduler PRNG (steal
/// victims, select tie-breaks — `wolf_rt::task::hooks::root_seed`).
/// Returns per-seed (seed, status, detail, stdout, stderr), or the
/// honest refusal.
#[allow(clippy::type_complexity)]
fn native_schedule_runs(
    file: &std::path::Path,
    std_root: Option<&std::path::Path>,
    seeds: &[Option<u64>],
    echo: Echo,
) -> Result<Vec<(Option<u64>, Status, String, String, String)>, (Status, String)> {
    native_test_runs(file, std_root, seeds, echo, false, "main")
}

#[allow(clippy::type_complexity)]
fn native_test_runs(
    file: &std::path::Path,
    std_root: Option<&std::path::Path>,
    seeds: &[Option<u64>],
    echo: Echo,
    release: bool,
    entry: &str,
) -> Result<Vec<(Option<u64>, Status, String, String, String)>, (Status, String)> {
    let dir = std::env::temp_dir().join(format!(
        "wolf-test-native-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.subsec_nanos())
            .unwrap_or(0)
    ));
    if std::fs::create_dir_all(&dir).is_err() {
        return Err((Status::Fail, "cannot create a scratch dir".to_string()));
    }
    let exe = dir.join(crate::exe_name("a.out"));
    let mut scratch = Sources::new();
    let compiled = crate::compile_native(
        file,
        std_root,
        &exe,
        &mut scratch,
        &crate::BuildOpts {
            release,
            test_entry: Some(entry.to_string()),
            ..crate::BuildOpts::ephemeral()
        },
        None,
    );
    let out = match compiled {
        Ok(()) => {
            let mut runs = Vec::with_capacity(seeds.len());
            for &seed in seeds {
                let mut cmd = std::process::Command::new(&exe);
                if let Some(s) = seed {
                    cmd.env("WOLF_SCHED_SEED", s.to_string());
                }
                let run = run_child(&mut cmd, echo);
                match run {
                    Err(e) => {
                        let _ = std::fs::remove_dir_all(&dir);
                        return Err((Status::Fail, format!("cannot run the test binary: {e}")));
                    }
                    Ok(o) => {
                        let stdout = String::from_utf8_lossy(&o.stdout).into_owned();
                        let stderr = String::from_utf8_lossy(&o.stderr).into_owned();
                        let trap_kind = stderr
                            .lines()
                            .filter_map(|line| {
                                line.rsplit_once("wolf-trap:")
                                    .map(|(_, kind)| kind.trim().to_string())
                            })
                            .next_back();
                        let (status, detail) = match (o.status.code(), trap_kind) {
                            (Some(code), Some(kind)) if code == wolf_rt::native::TRAP_EXIT_CODE => {
                                (Status::Fail, format!("trap({kind})"))
                            }
                            (Some(0), _) => (Status::Pass, "exit(0)".to_string()),
                            (Some(code), _) => (Status::Fail, format!("exit({code})")),
                            (None, _) => (Status::Fail, "died without an exit code".to_string()),
                        };
                        runs.push((seed, status, detail, stdout, stderr));
                    }
                }
            }
            Ok(runs)
        }
        Err(crate::BuildStop::Refused { reason, .. }) => Err((Status::Unsupported, reason)),
        Err(crate::BuildStop::Errors(_)) => Err((Status::Rejected, "does not compile".to_string())),
        Err(crate::BuildStop::Environment(msg)) => Err((Status::Fail, msg)),
    };
    let _ = std::fs::remove_dir_all(&dir);
    out
}

/// Run a test binary to its end with its output captured — and, under
/// `--nocapture` (s250, wolf-lang#810), echoed as it arrives: the
/// test's standard output to this process's (to its standard error when
/// [`Echo::Stderr`], `--json`'s case) and its standard error to this
/// process's. The capture is the verdict's either way (the trap line is
/// read from it). Standard input is the null device, as `output()`'s.
fn run_child(cmd: &mut std::process::Command, echo: Echo) -> std::io::Result<std::process::Output> {
    use std::process::Stdio;
    if echo == Echo::Off {
        return cmd.output();
    }
    fn pump(mut from: impl std::io::Read, to_stderr: bool) -> Vec<u8> {
        use std::io::Write as _;
        let mut all = Vec::new();
        let mut buf = [0u8; 8192];
        loop {
            match from.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    all.extend_from_slice(&buf[..n]);
                    // An echo that cannot be written is the reader's
                    // loss; the capture is the run's truth.
                    if to_stderr {
                        let mut e = std::io::stderr().lock();
                        let _ = e.write_all(&buf[..n]);
                        let _ = e.flush();
                    } else {
                        let mut o = std::io::stdout().lock();
                        let _ = o.write_all(&buf[..n]);
                        let _ = o.flush();
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(_) => break,
            }
        }
        all
    }
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let out = child.stdout.take().expect("stdout is piped");
    let err = child.stderr.take().expect("stderr is piped");
    let out_to_stderr = echo == Echo::Stderr;
    let t_out = std::thread::spawn(move || pump(out, out_to_stderr));
    let t_err = std::thread::spawn(move || pump(err, true));
    let status = child.wait()?;
    let stdout = t_out.join().unwrap_or_default();
    let stderr = t_err.join().unwrap_or_default();
    Ok(std::process::Output {
        status,
        stdout,
        stderr,
    })
}

/// Split a per-run seed from the root (SplitMix64 over root, test
/// name, and run index — deterministic, collision-spread).
fn derive_seed(root: u64, qualified: &str, k: u64) -> u64 {
    let mut h: u64 = root ^ 0x9E37_79B9_7F4A_7C15u64.wrapping_mul(k.wrapping_add(1));
    for b in qualified.bytes() {
        h = (h ^ u64::from(b)).wrapping_mul(0x100_0000_01B3);
    }
    // SplitMix64 finalizer.
    h = h.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut z = h;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    // Stay in the simple-seed namespace (bit 62 clear, [sched.seed]).
    (z ^ (z >> 31)) & !(1u64 << 62)
}

/// A file whose ladder refused before tests could run: every test in
/// it is unknowable, so the file reports one unsupported entry — the
/// conservatism ledger, never a silent skip.
fn report_file_unsupported(tally: &mut Tally, json: bool, display: &str, construct: &str) {
    tally.unsupported += 1;
    if json {
        println!(
            "{}",
            serde_json::json!({
                "schema": "wolf-test/0", "event": "test", "file": display,
                "name": "<file>", "status": "unsupported", "detail": construct,
            })
        );
    } else {
        println!("test {display} ... unsupported ({construct})");
    }
}
