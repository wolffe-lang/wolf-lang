//! s247 (ruling #90, `[os.proc.fork]`) — the fork: a child that keeps
//! running wolf code, sound beside the runtime's own threads.
//!
//! Each witness is a fixture under `fixtures/fork/`, built on the native
//! and release tiers and run where a fork may run:
//!
//! - **linux**: inside a throwaway `--network none` container of its own,
//!   NO init (the shell is process 1, so the programs are not), the test's
//!   own directory at `/w` its working directory; each row again under
//!   `taskset` on four CPUs of the allocation, asked from inside (wolf-lang#570), where the place
//!   has four cpus. `WOLF_FORK_ENGINE` names the engine (otherwise the
//!   first of `docker` and `podman` that answers), `WOLF_FORK_IMAGE` the
//!   image (default `docker.io/library/ubuntu:24.04`). Where no engine
//!   runs it the witnesses SKIP, loudly and by name, and
//!   **`WOLF_FORK_REQUIRE_CONTAINER=1` (CI's linux job) makes that a
//!   failure**.
//! - **macOS**: on CI's throwaway runner only (`GITHUB_ACTIONS`).
//!
//! **No process is forked on a host otherwise; every fork loop is capped
//! (the storm at 64 children, killed by recorded pid and reaped; the
//! timing loop at the count it is given); nothing is signalled that the
//! program did not start or is not.** Every row's stdout and stderr is
//! printed as a `REPORT` line, so a green log is the table.
//!
//! **Red at trunk** (`85dab5d7`, 0.2.33): every fixture is E0301,
//! `os_fork` not in scope — a compile error the build step fails on
//! (never a skip). **Red with the child's re-making planted out**: the hub
//! row (the child's trampoline writes the parent's self-pipe: the parent's
//! poll takes the child's TERMINATE, the child is killed at the cap) and
//! the readiness-set row (the child's waits ride the parent's epoll set or
//! a kqueue it was never handed: killed at the cap).
//!
//! The checked machine answers `unsupported` on every host (ruling #95 R4 C:
//! it is the `wolf` process interpreting the program, and a program's
//! windows path runs there instead); lupin 0.1.54, the pairing, does not
//! resolve the name, and a newer lupin is held to a refusal by name (it
//! admits no `unsafe`, and Rust's standard library has no fork; a
//! wolf-interp issue). Both run on the host: neither forks.

mod lane_exit;
mod test_cpus;

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

fn wolf() -> &'static str {
    lane_exit::wolf()
}

/// A `REPORT` line for the CI log even when the test passes: the
/// process's own standard error, past libtest's capture.
fn report(line: &str) {
    use std::io::Write as _;
    let mut err = std::io::stderr().lock();
    let _ = writeln!(err, "{line}");
    let _ = err.flush();
}

/// The pairing at this lane, which predates `os_fork`.
const PRE_MIRROR_LUPIN: &str = "0.1.54";

#[derive(Debug)]
struct Obs {
    verdict: String,
    stdout: String,
    reason: String,
    version: String,
}

fn parse_obs(bytes: &[u8], what: &str) -> Obs {
    let text = String::from_utf8_lossy(bytes).replace('\r', "");
    let rec: serde_json::Value = text
        .lines()
        .rev()
        .find_map(|l| {
            l.find('{')
                .and_then(|i| serde_json::from_str(l[i..].trim()).ok())
        })
        .unwrap_or_else(|| panic!("{what} record parses: {text}"));
    let field = |k: &str| rec[k].as_str().unwrap_or("").to_string();
    Obs {
        verdict: field("verdict"),
        stdout: field("stdout_inline"),
        reason: {
            let r = field("x-unsupported");
            if r.is_empty() {
                field("x-unsupported-construct")
            } else {
                r
            }
        },
        version: field("impl_version"),
    }
}

fn fixture(name: &str) -> PathBuf {
    let p = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/fork")
        .join(name);
    assert!(p.is_file(), "fixture missing: {}", p.display());
    p
}

/// A fresh working directory of the test's own.
fn scratch(test: &str) -> PathBuf {
    let d = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join("fork_lanes")
        .join(test);
    if d.exists() {
        std::fs::remove_dir_all(&d).expect("old scratch removed");
    }
    std::fs::create_dir_all(&d).expect("scratch dir");
    d
}

/// The native or release binary of `entry`, as `dir/<stem>-<tier>`. A
/// compile error FAILS the gate (it is the defect at a pre-fix head,
/// never an environment); an environment that cannot build the tier
/// skips loudly.
fn build(entry: &Path, dir: &Path, stem: &str, release: bool) -> Option<PathBuf> {
    let tier = if release { "release" } else { "native" };
    let exe = dir.join(format!("{stem}-{tier}{}", std::env::consts::EXE_SUFFIX));
    let mut cmd = Command::new(wolf());
    cmd.arg("build")
        .arg(entry)
        .arg("-o")
        .arg(&exe)
        .arg("--no-cache");
    if release {
        cmd.arg("--release");
    }
    let out = cmd.output().expect("wolf build runs");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !stderr.contains("error["),
        "wolf build {} refused the program (a compile error is the defect, never a skip):\n{stderr}",
        entry.display()
    );
    if lane_exit::skipped(&out, tier, "wolf build") {
        eprintln!(
            "SKIP: environment cannot build the {tier} tier: {}",
            stderr.trim()
        );
        return None;
    }
    assert!(out.status.success(), "wolf build failed: {stderr}");
    Some(exe)
}

// ------------------------------------------------- the checked machine --

/// The checked machine answers `os_fork` with `unsupported` on every host
/// (ruling #95 R4 C), the row a program meets on windows: `main.lu` prints
/// it and ends 1, as a native windows binary does. lupin 0.1.54 does not
/// resolve the name; a newer lupin refuses it by name, and on windows, which
/// has no fork to refuse, answers the row itself. Neither forks the process
/// it runs in.
#[test]
fn the_checked_machine_answers_unsupported_and_lupin_refuses() {
    let dir = scratch("machines");
    let entry = fixture("main.lu");
    let out = Command::new(wolf())
        .arg("conform-run")
        .arg(&entry)
        .arg("--checked")
        .arg("--json")
        .current_dir(&dir)
        .stdin(Stdio::null())
        .output()
        .expect("conform-run runs");
    let checked = parse_obs(&out.stdout, "the checked machine's record");
    report(&format!(
        "REPORT checked on main.lu: {} {:?} {}",
        checked.verdict, checked.stdout, checked.reason
    ));
    assert_eq!(
        (checked.verdict.as_str(), checked.stdout.as_str()),
        ("exit(1)", "fork: unsupported\n"),
        "the checked machine answers os_fork unsupported (ruling #95 R4 C): {checked:?}"
    );
    let Some(l) = lane_exit::lupin(lane_exit::Scope::Part) else {
        return;
    };
    let out = Command::new(&l)
        .arg("conform-run")
        .arg(&entry)
        .arg("--json")
        .current_dir(&dir)
        .stdin(Stdio::null())
        .output()
        .expect("lupin runs");
    let obs = parse_obs(&out.stdout, "lupin's record");
    report(&format!(
        "REPORT lupin {} on main.lu: {} {}",
        obs.version, obs.verdict, obs.reason
    ));
    if cfg!(windows) && obs.version != PRE_MIRROR_LUPIN {
        assert_eq!(
            (obs.verdict.as_str(), obs.stdout.as_str()),
            ("exit(1)", "fork: unsupported\n"),
            "lupin answers os_fork as the compiler does on windows: {obs:?}"
        );
        return;
    }
    assert_eq!(obs.verdict, "unsupported", "lupin refuses os_fork: {obs:?}");
    assert!(
        obs.reason.contains("`os_fork`"),
        "lupin's refusal names the call: {}",
        obs.reason
    );
    if obs.version == PRE_MIRROR_LUPIN {
        assert!(
            obs.reason.contains("does not resolve"),
            "lupin {} predates os_fork: {}",
            obs.version,
            obs.reason
        );
    }
}

/// Windows has no fork: the call answers `unsupported`, by name, on both
/// compiled tiers.
#[cfg(windows)]
#[test]
fn a_fork_on_windows_is_unsupported() {
    let dir = scratch("windows");
    for release in [false, true] {
        let Some(exe) = build(&fixture("main.lu"), &dir, "main", release) else {
            continue;
        };
        let out = Command::new(&exe)
            .current_dir(&dir)
            .stdin(Stdio::null())
            .output()
            .expect("the program runs");
        let stdout = String::from_utf8_lossy(&out.stdout).replace('\r', "");
        report(&format!("REPORT main.lu on windows: {stdout:?}"));
        assert_eq!(stdout, "fork: unsupported\n");
        assert_eq!(out.status.code(), Some(1));
    }
}

// ------------------------------------------------------------ the place --

/// Where the forks run: a throwaway container (linux) or CI's runner
/// (macOS).
#[cfg(unix)]
struct Live {
    /// `Some(engine)` in a container; `None` on the runner itself.
    engine: Option<String>,
    /// The test's own directory: `/w` in the container, the cwd on the
    /// runner. The binaries are built into it.
    dir: PathBuf,
}

#[cfg(unix)]
fn image() -> String {
    std::env::var("WOLF_FORK_IMAGE").unwrap_or_else(|_| "docker.io/library/ubuntu:24.04".into())
}

#[cfg(unix)]
impl Live {
    /// The place to run, or a loud skip (a failure where CI requires it).
    fn new(test: &str) -> Option<Live> {
        let dir = scratch(test);
        if cfg!(target_os = "macos") {
            if std::env::var("GITHUB_ACTIONS").as_deref() != Ok("true") {
                lane_exit::absent(
                    lane_exit::Scope::Whole,
                    "disposable-runner",
                    &format!(
                        "{test}: not CI's throwaway runner — the fork witnesses run on macOS \
                     only there"
                    ),
                );
                return None;
            }
            return Some(Live { engine: None, dir });
        }
        let required = std::env::var_os("WOLF_FORK_REQUIRE_CONTAINER").is_some();
        let candidates: Vec<String> = match std::env::var("WOLF_FORK_ENGINE") {
            Ok(e) => vec![e],
            Err(_) => vec!["docker".into(), "podman".into()],
        };
        let mut why = Vec::new();
        for e in &candidates {
            let out = Command::new(e)
                .args(["run", "--rm", "--network", "none"])
                .arg(image())
                .args(["sh", "-c", "echo $$"])
                .stdin(Stdio::null())
                .output();
            match out {
                Ok(o) if o.status.success() => {
                    let pid = String::from_utf8_lossy(&o.stdout).trim().to_string();
                    assert_eq!(
                        pid, "1",
                        "{e}: the container's shell is not its pid namespace's process 1"
                    );
                    return Some(Live {
                        engine: Some(e.clone()),
                        dir,
                    });
                }
                Ok(o) => why.push(format!(
                    "{e}: {}",
                    String::from_utf8_lossy(&o.stderr)
                        .lines()
                        .next()
                        .unwrap_or("")
                )),
                Err(err) => why.push(format!("{e}: {err}")),
            }
        }
        assert!(
            !required,
            "WOLF_FORK_REQUIRE_CONTAINER is set and no engine ran {} — {test} did not run: \
             {why:?}",
            image()
        );
        lane_exit::absent(
            lane_exit::Scope::Whole,
            "container",
            &format!(
                "{test}: no container engine ran {} ({why:?}) — the fork witnesses did not run",
                image()
            ),
        );
        None
    }

    /// A path in the test's directory as the program sees it.
    fn at(&self, name: &str) -> String {
        match self.engine {
            Some(_) => format!("/w/{name}"),
            None => self.dir.join(name).display().to_string(),
        }
    }

    /// `script` under `sh -c` in the test's directory: in a throwaway
    /// container (no network, NO init, the directory at `/w` read-write
    /// and its working directory), or on the runner.
    fn sh(&self, script: &str) -> Output {
        let mut cmd = match &self.engine {
            Some(e) => {
                let mut c = Command::new(e);
                c.args(["run", "--rm", "--network", "none"]);
                c.arg("-v").arg(format!("{}:/w", self.dir.display()));
                c.args(["-w", "/w"]).arg(image()).args(["sh", "-c", script]);
                c
            }
            None => {
                let mut c = Command::new("sh");
                c.args(["-c", script]).current_dir(&self.dir);
                c
            }
        };
        cmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        cmd.output().expect("the engine (or sh) runs")
    }

    /// The cpus the place has (four or more lights the taskset rows).
    fn four_cpus(&self) -> bool {
        if cfg!(target_os = "macos") {
            return false;
        }
        let out = self.sh("nproc");
        String::from_utf8_lossy(&out.stdout)
            .trim()
            .parse::<usize>()
            .unwrap_or(1)
            >= 4
    }
}

/// Each compiled machine's row for `entry`: its label and the command the
/// place runs (the binary, or `taskset` on four CPUs of the allocation and the binary).
#[cfg(unix)]
fn rows(live: &Live, entry: &Path, stem: &str, test: &str) -> Vec<(String, String)> {
    // The pinned rows: four of the allocation (`test_cpus`, wolf-lang#925),
    // asked of the place's own `taskset`.
    let four = if live.four_cpus() {
        test_cpus::subset(4, test)
    } else {
        if cfg!(target_os = "linux") {
            lane_exit::absent(
                lane_exit::Scope::Part,
                "four-cpus",
                &format!("{test}: fewer than four cpus — the pinned rows did not run"),
            );
        }
        None
    };
    let mut out = Vec::new();
    for release in [false, true] {
        let tier = if release { "release" } else { "native" };
        let Some(exe) = build(entry, &live.dir, stem, release) else {
            continue;
        };
        let name = exe.file_name().unwrap().to_string_lossy().to_string();
        out.push((tier.to_string(), live.at(&name)));
        if let Some(list) = &four {
            out.push((
                format!("{tier} taskset -c {list}"),
                format!("taskset -c {list} {}", live.at(&name)),
            ));
        }
    }
    out
}

/// Run every row of `name` through `wrap` (the command line around the
/// row's program) and hold its stdout, `rc=` line included, to `want`.
#[cfg(unix)]
fn every_row(test: &str, name: &str, wrap: &dyn Fn(&Live, &str) -> String, want: &str) {
    let Some(live) = Live::new(test) else {
        return;
    };
    let entry = fixture(name);
    let stem = name.trim_end_matches(".lu");
    for (row, prog) in rows(&live, &entry, stem, test) {
        let out = live.sh(&wrap(&live, &prog));
        let stdout = String::from_utf8_lossy(&out.stdout).replace('\r', "");
        report(&format!(
            "REPORT {name} {row}: {} || {}",
            stdout.replace('\n', " | "),
            String::from_utf8_lossy(&out.stderr).replace('\n', " | ")
        ));
        assert_eq!(stdout, want, "{name}, the {row} binary");
    }
}

#[cfg(unix)]
fn plain(_: &Live, prog: &str) -> String {
    format!("{prog}; echo rc=$?")
}

// -------------------------------------------------------- the witnesses --

/// A fork from `main` with nothing started: the child's own pid, the
/// parent as its parent, `(0, -1)`; the parent's `(pid, h)`, with
/// `os_proc_pid(h)` the child and `os_wait_status(h)` its exit code; a
/// second wait `io`.
#[cfg(unix)]
#[test]
fn a_fork_from_main() {
    every_row(
        "main",
        "main.lu",
        &plain,
        "child: pid is new true, ppid is the parent true, handle -1\n\
         parent: pid > 0 true, handle 0, os_proc_pid names it true, status 7\n\
         parent: a second wait: io\n\
         rc=0\n",
    );
}

/// Fork then `os_exec`, the common shape: the new program keeps the
/// child's pid.
#[cfg(unix)]
#[test]
fn a_fork_then_exec_keeps_the_pid() {
    every_row(
        "exec",
        "exec.lu",
        &plain,
        "exec: the new program's pid is the child's true, status 0\nrc=0\n",
    );
}

/// A child's child, and the wait tables: the parent's children are not
/// the child's (`io`, as `ECHILD`), the child's poll sees none live, and
/// each waits for its own.
#[cfg(unix)]
#[test]
fn a_fork_chain_and_the_wait_tables() {
    every_row(
        "chain",
        "chain.lu",
        &plain,
        "child: wait on the parent's spawn: io\n\
         child: wait on a handle it never had: io\n\
         child: poll (-1, 0)\n\
         grandchild: its parent is the child true\n\
         child: grandchild handle 1, status 5, a -1 b -1\n\
         parent: child handle 1 status 9, spawn handle 0 status 3\n\
         rc=0\n",
    );
}

/// The hub across a fork: a TERMINATE to the child is the child's and
/// never the parent's, and the reverse. The place's own SigBlk and SigIgn
/// are printed first (linux), so a red row can be read against them. Then
/// again with TERMINATE BLOCKED from the start (`blockexec.c`, the mask a
/// job inherits from a shell that blocks it): the parent's listen has its
/// drain thread unblock it there, and the child's first wait makes a drain
/// thread of the child's that must unblock it again — without that, the
/// child's TERMINATE pends for ever and the parent's cap kills it.
///
/// Which row tells a child that kept the parent's pipes (the hub plant):
/// on linux the plain row — the child's trampoline writes the parent's
/// pipe, the parent's drain thread takes the byte, and the child, parked in
/// a futex wait the handler does not end, is killed at the cap (CI
/// 39314575470); on macOS the BLOCKED row — there a handler run on the
/// child's only thread ends its condvar wait, and the child's own look
/// drains the inherited pipe before the parent's drain thread does, so the
/// plain row is a race the child wins, while with TERMINATE blocked nothing
/// in the child can take it (the same run: killed at the cap).
#[cfg(unix)]
#[test]
fn the_hub_is_the_childs_own() {
    let want = "hub: the child took its TERMINATE true\n\
                hub: child status 0, the parent heard the child's TERMINATE false\n\
                hub: the second child heard the parent's TERMINATE false\n\
                hub: the parent took its TERMINATE true, second child status 0\n\
                rc=0\n";
    let mask = |_: &Live, prog: &str| {
        let status = if cfg!(target_os = "linux") {
            "grep -E 'SigBlk|SigIgn' /proc/self/status >&2; "
        } else {
            ""
        };
        format!("{status}{prog}; echo rc=$?")
    };
    every_row("hub", "hub.lu", &mask, want);
    let Some(live) = Live::new("hub_blocked") else {
        return;
    };
    let exe = live.dir.join("blockexec");
    let mut cc = Command::new("cc");
    cc.arg("-O2")
        .arg("-o")
        .arg(&exe)
        .arg(fixture("blockexec.c"));
    if cfg!(target_os = "linux") {
        cc.arg("-static");
    }
    let built = cc.output().map(|o| o.status.success()).unwrap_or(false);
    if !built {
        assert!(
            std::env::var_os("WOLF_FORK_REQUIRE_CONTAINER").is_none(),
            "no cc built blockexec.c where the fork witnesses are required"
        );
        lane_exit::absent(
            lane_exit::Scope::Whole,
            "cc",
            "the_hub_is_the_childs_own's blocked row: no cc built blockexec.c",
        );
        return;
    }
    // SIGTERM is 15 on linux and macOS.
    let term = libc::SIGTERM;
    for (row, prog) in rows(&live, &fixture("hub.lu"), "hub", "hub_blocked") {
        // `taskset -c 0-3 /w/hub-…` → `taskset -c 0-3 /w/blockexec 15 /w/hub-…`
        let line = match prog.rsplit_once(' ') {
            Some((pre, bin)) => format!("{pre} {} {term} {bin}", live.at("blockexec")),
            None => format!("{} {term} {prog}", live.at("blockexec")),
        };
        let out = live.sh(&format!("{line}; echo rc=$?"));
        let stdout = String::from_utf8_lossy(&out.stdout).replace('\r', "");
        report(&format!(
            "REPORT hub.lu with TERMINATE blocked from the start, {row}: {} || {}",
            stdout.replace('\n', " | "),
            String::from_utf8_lossy(&out.stderr).replace('\n', " | ")
        ));
        assert_eq!(
            stdout, want,
            "hub.lu with TERMINATE blocked from the start, {row}"
        );
    }
}

/// s275 (wolf-lang#1006, pelt#98): the hub's drain thread outlives every
/// fork. pelt lane sh34's witness on the intrinsics (`drain.lu`): CHILD
/// listened, eight forks back to back whose children end at once, the
/// thread count read before each reap, 1,000 rounds a row. An earlier
/// child's SIGCHLD lands on the drain thread while a later fork holds it
/// (the fork blocks every catchable signal on the caller), so its poll
/// answers EINTR and it parks for the hold; until s275 it read errno after
/// that park, whose futex could answer EAGAIN first, and it ended. On
/// linux the count falls (exit 1); a stall in the reap's `os_signal_wait`
/// is ended by the row's cap (`timeout` in the container, exit 124; perl's
/// `alarm` on CI's macOS runner, exit 142, `fs_gaps_lanes`'s watchdog) and
/// is the only sign elsewhere. sh34 measured 9 of 10 runs red on four CPUs
/// at 0.2.36; s275's note has the rates at trunk and at the fix.
#[cfg(unix)]
#[test]
fn the_drain_thread_outlives_every_fork() {
    every_row(
        "drain",
        "drain.lu",
        &|live: &Live, prog: &str| {
            let cap = if live.engine.is_some() {
                "timeout 120"
            } else {
                "perl -e 'alarm 120; exec @ARGV or die'"
            };
            format!("{cap} {prog} 1000; echo rc=$?")
        },
        "drain: 1000 rounds of 8 forks, the drain thread at every one true\n\
         rc=0\n",
    );
}

/// s284 (wolf-lang#1022, R-s284-4): how many runs the churn row makes, at
/// most (`the_drain_thread_outlives_every_fork_beside_churning_neighbours`),
/// sized from CI's measured rate; `WOLF_FORK_CHURN_RUNS` asks for another
/// count.
#[cfg(unix)]
const DRAIN_CHURN_RUNS: usize = 40;
/// s284: the churn row's neighbour containers, started back to back.
#[cfg(unix)]
const DRAIN_CHURN_NEIGHBOURS: usize = 4;

/// s284 (wolf-lang#1022): the drain row's stall, reproduced. A fork's release
/// that landed between the drain thread's failed claim and a second look at
/// its state sent the thread to work with the state still saying "in its
/// poll"; the next fork, microseconds behind in drain.lu's loop, claimed it
/// there and copied the hub's state lock held, and the child waited for ever
/// at its first use of the hub. The parent's reap then parked until the cap
/// (`rc=124`, 3 of 5 CI runs of the drain row on 2026-11-06). The race needs
/// the debug-profile runtime that `cargo test`'s `wolf` links (a release
/// runtime's path back to its poll is too quick for the next hold to land
/// in), so this row builds the native tier only: both tiers link the same
/// runtime.
///
/// **The stated contention** is CI's: while drain.lu runs, pinned to four
/// CPUs of the allocation where the place has four, four neighbour
/// containers are started back to back through the same engine, each 100
/// fork+execs of `/bin/true` on the same CPUs, as the other fork rows start
/// theirs beside the drain row in CI's job (every CI stall began with them
/// running). drain.lu runs up to `DRAIN_CHURN_RUNS` times, each under the
/// drain row's own `timeout 120`, and the row is red at the first run that is
/// not the 1,000-round line.
///
/// **How often it misses** a reintroduced race, from the measured rates of a
/// 1,000-round run with the debug runtime:
/// - **On CI's linux runner**, the drain row stalled 3 times in the 20 lanes
///   of its last 5 runs before the fix (about 15% a run), so 40 runs miss
///   about 0.15% of the time (0.85^40). This is the row's default.
/// - **On the lane's linux host** (s284's note, H1), it was 3 stalls in 246
///   runs (about 1.2%), so 40 runs miss about 61% of the time there and 400
///   runs about 0.7%. A local take that must see the row red sets
///   `WOLF_FORK_CHURN_RUNS=400`; it stops at its first stall.
///
/// A host with no container engine has no neighbours to start: CI's macOS
/// runner skips the row by name, as a box with no engine skips every row here.
#[cfg(unix)]
#[test]
fn the_drain_thread_outlives_every_fork_beside_churning_neighbours() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    const GREEN: &str = "drain: 1000 rounds of 8 forks, the drain thread at every one true";
    let test = "drain-churn";
    let Some(live) = Live::new(test) else {
        return;
    };
    let Some(engine) = live.engine.clone() else {
        lane_exit::absent(
            lane_exit::Scope::Whole,
            "container",
            &format!(
                "{test}: no container engine to start the neighbours with (CI's macOS \
             runner) — the churn row did not run"
            ),
        );
        return;
    };
    let runs = match std::env::var("WOLF_FORK_CHURN_RUNS") {
        Ok(v) => v
            .parse::<usize>()
            .ok()
            .filter(|&n| n > 0)
            .unwrap_or_else(|| panic!("WOLF_FORK_CHURN_RUNS={v:?} is not a run count")),
        Err(_) => DRAIN_CHURN_RUNS,
    };
    let Some(exe) = build(&fixture("drain.lu"), &live.dir, "drain", false) else {
        return;
    };
    let four = if live.four_cpus() {
        test_cpus::subset(4, test)
    } else {
        None
    };
    let pin = four
        .as_ref()
        .map(|list| format!("taskset -c {list} "))
        .unwrap_or_default();
    let stop = Arc::new(AtomicBool::new(false));
    let started = Arc::new(AtomicUsize::new(0));
    let refused = Arc::new(AtomicUsize::new(0));
    let neighbour =
        format!("{pin}sh -c 'i=0; while [ $i -lt 100 ]; do /bin/true; i=$((i+1)); done'");
    let neighbours: Vec<_> = (0..DRAIN_CHURN_NEIGHBOURS)
        .map(|_| {
            let (engine, neighbour) = (engine.clone(), neighbour.clone());
            let (stop, started, refused) = (stop.clone(), started.clone(), refused.clone());
            std::thread::spawn(move || {
                while !stop.load(Ordering::SeqCst) {
                    let ran = Command::new(&engine)
                        .args(["run", "--rm", "--network", "none"])
                        .arg(image())
                        .args(["sh", "-c", &neighbour])
                        .stdin(Stdio::null())
                        .stdout(Stdio::null())
                        .stderr(Stdio::null())
                        .status();
                    match ran {
                        Ok(st) if st.success() => started.fetch_add(1, Ordering::SeqCst),
                        _ => refused.fetch_add(1, Ordering::SeqCst),
                    };
                }
            })
        })
        .collect();
    let prog = live.at(&exe.file_name().unwrap().to_string_lossy());
    let script = format!(
        "i=0; while [ $i -lt {runs} ]; do \
         out=$(timeout 120 {pin}{prog} 1000); rc=$?; \
         if [ \"$rc\" != 0 ] || [ \"$out\" != '{GREEN}' ]; then \
         echo \"run $i of {runs}: $out rc=$rc\"; exit 0; fi; \
         i=$((i+1)); done; \
         echo 'drain beside churn: {runs} of {runs} runs, the drain \
         thread at every fork true'"
    );
    let t0 = std::time::Instant::now();
    let out = live.sh(&script);
    let secs = t0.elapsed().as_secs_f64();
    stop.store(true, Ordering::SeqCst);
    for n in neighbours {
        n.join().expect("a neighbour loop");
    }
    let stdout = String::from_utf8_lossy(&out.stdout).replace('\r', "");
    report(&format!(
        "REPORT drain.lu native beside {DRAIN_CHURN_NEIGHBOURS} churning neighbours{}: {} || {} \
         || {:.1} s, {} neighbour containers ran, {} refused",
        four.as_ref()
            .map(|l| format!(", taskset -c {l}"))
            .unwrap_or_default(),
        stdout.replace('\n', " | "),
        String::from_utf8_lossy(&out.stderr).replace('\n', " | "),
        secs,
        started.load(Ordering::SeqCst),
        refused.load(Ordering::SeqCst)
    ));
    assert_eq!(
        stdout,
        format!(
            "drain beside churn: {runs} of {runs} runs, the drain thread \
             at every fork true\n"
        ),
        "drain.lu beside churning neighbours (a stall is rc=124: a forked child copied the hub \
         lock held, wolf-lang#1022)"
    );
}

/// The readiness set across a fork: parent and child each parked in their
/// own reactor at once, a net round trip between them, then a deadline in
/// the child that must fire (its own timer wheel). Under the reactor plant
/// linux never resolves the child's waits (CI 39316571453); macOS resolves
/// them at once and the round trip survives, so the deadline is the row
/// that tells there (the same run's census: killed at the cap).
#[cfg(unix)]
#[test]
fn the_readiness_set_is_the_childs_own() {
    every_row(
        "reactor",
        "reactor.lu",
        &plain,
        "reactor: the child took pong\n\
         reactor: the child's second read: timeout\n\
         reactor: the parent took ping, child status 0\n\
         rc=0\n",
    );
}

/// The `busy` rule: a fork with a task parked, and from inside a task,
/// answers `busy`; after the scope, a fork works and the child's own pool
/// runs its tasks.
#[cfg(unix)]
#[test]
fn the_busy_rule_and_the_pool() {
    every_row(
        "tasks",
        "tasks.lu",
        &plain,
        "tasks: a fork with a task parked: busy\n\
         tasks: a fork from inside a task: busy\n\
         tasks: the child's own tasks ran, sum 6\n\
         tasks: after the scope a fork works, child status 0\n\
         tasks: a fork right after each of 300 one-task scopes: busy 0 times\n\
         rc=0\n",
    );
}

/// `[os.proc.fds]`'s rows across a fork: one write offset, one read
/// offset, a pipe end inherited.
#[cfg(unix)]
#[test]
fn descriptors_and_offsets_are_shared() {
    let dir = |live: &Live, prog: &str| format!("{prog} {}; echo rc=$?", live.at(""));
    every_row(
        "fds",
        "fds.lu",
        &dir,
        "fds: one write offset: abc\n\
         fds: the child read 2\n\
         fds: one read offset: 1 then the child, then 3\n\
         fds: a pipe end inherited: via the pipe\n\
         rc=0\n",
    );
}

/// A forked child in the foreground group writes to the terminal: the
/// program runs as the leader of a fresh pseudo-terminal's session
/// (`script`: util-linux's `-qec` on linux, the BSD form on macOS), and
/// the transcript is held.
#[cfg(unix)]
#[test]
fn a_child_in_the_foreground_writes_to_the_terminal() {
    let Some(live) = Live::new("tty") else {
        return;
    };
    let entry = fixture("tty.lu");
    for (row, prog) in rows(&live, &entry, "tty", "tty") {
        let script = if cfg!(target_os = "linux") {
            format!("script -qec '{prog}' /dev/null; echo rc=$?")
        } else {
            format!("script -q /dev/null {prog}; echo rc=$?")
        };
        let out = live.sh(&script);
        let stdout = String::from_utf8_lossy(&out.stdout).replace('\r', "");
        report(&format!(
            "REPORT tty.lu {row}: {} || {}",
            stdout.replace('\n', " | "),
            String::from_utf8_lossy(&out.stderr).replace('\n', " | ")
        ));
        assert!(
            stdout.contains(
                "inherited the parent's group true, in the foreground true, writes to the terminal\n"
            ),
            "tty.lu, the {row} binary: the child's line: {stdout:?}"
        );
        assert!(
            stdout.contains("tty: child status 0, the parent took the terminal back true\n"),
            "tty.lu, the {row} binary: the parent's line: {stdout:?}"
        );
        assert!(
            stdout.ends_with("rc=0\n"),
            "tty.lu, the {row} binary: {stdout:?}"
        );
    }
}

/// A bounded storm: 64 children, each killed by its recorded pid and
/// reaped. Then a host refusal before the cap — a user's low
/// `RLIMIT_NPROC` (linux: user 1000 in the container; macOS: the runner's
/// user, whose processes already pass it) — answers `io` with the host's
/// number, and the children made until then are killed and reaped.
#[cfg(unix)]
#[test]
fn a_bounded_storm_and_the_hosts_refusal() {
    every_row(
        "storm",
        "storm.lu",
        &plain,
        "storm: 64 forked of a cap of 64, 64 killed by recorded pid, 64 reaped, 64 ended by KILL\n\
         rc=0\n",
    );
    let Some(live) = Live::new("storm_limit") else {
        return;
    };
    for (row, prog) in rows(&live, &fixture("storm.lu"), "storm", "storm_limit") {
        // `exec`, so the shell that lowers the limit forks nothing under
        // it (macOS: the runner's user already has more processes than 12,
        // and a `bash` fork there is refused before the program runs).
        let script = if live.engine.is_some() {
            format!(
                "setpriv --reuid=1000 --regid=1000 --clear-groups bash -c 'ulimit -u 12; exec \
                 {prog}'; echo rc=$?"
            )
        } else {
            format!("bash -c 'ulimit -u 12; exec {prog}'; echo rc=$?")
        };
        let out = live.sh(&script);
        let stdout = String::from_utf8_lossy(&out.stdout).replace('\r', "");
        report(&format!(
            "REPORT storm.lu under a low RLIMIT_NPROC, {row}: {} || {}",
            stdout.replace('\n', " | "),
            String::from_utf8_lossy(&out.stderr).replace('\n', " | ")
        ));
        assert!(
            stdout.starts_with("storm: refused before the cap true: io (host code "),
            "storm.lu, the {row} binary under a low RLIMIT_NPROC: {stdout:?}"
        );
        assert!(
            stdout
                .ends_with("every child made killed true, reaped true, ended by KILL true\nrc=0\n"),
            "storm.lu, the {row} binary under a low RLIMIT_NPROC: {stdout:?}"
        );
    }
}

/// The pelt shape, fork, run, wait, 200 times a shape: every status 0. The
/// milliseconds are REPORTed, never held (a timing is the PR's evidence,
/// measured on kasumi; a runner's is noise); dash's command substitution
/// loops beside them where the place has dash.
#[cfg(unix)]
#[test]
fn the_pelt_shape_loop() {
    let Some(live) = Live::new("loop") else {
        return;
    };
    let entry = fixture("loop.lu");
    for (row, prog) in rows(&live, &entry, "loop", "loop") {
        for shape in ["exit", "exec", "spawn"] {
            let out = live.sh(&format!("{prog} {shape} 200; echo rc=$?"));
            let stdout = String::from_utf8_lossy(&out.stdout).replace('\r', "");
            report(&format!(
                "REPORT loop.lu {row} {shape}: {} || {}",
                stdout.replace('\n', " | "),
                String::from_utf8_lossy(&out.stderr).replace('\n', " | ")
            ));
            assert_eq!(
                stdout,
                format!("loop: {shape} 200, every status 0 true\nrc=0\n"),
                "loop.lu, the {row} binary, {shape}"
            );
        }
    }
    let dash = live.sh(
        "command -v dash >/dev/null || exit 0; for b in 'x=$(true)' 'x=$(/bin/true)'; do \
         s=$(date +%s%N); dash -c \"i=0; while [ \\$i -lt 200 ]; do $b; i=\\$((i+1)); done\"; \
         e=$(date +%s%N); echo \"dash $b x 200: $(( (e - s) / 1000000 )) ms\"; done",
    );
    report(&format!(
        "REPORT dash beside it: {}",
        String::from_utf8_lossy(&dash.stdout).replace('\n', " | ")
    ));
}

/// A toy subshell, the shape pelt's sh20 ports: traps back to default in
/// the child, a program run there, the status as a shell reports it.
#[cfg(unix)]
#[test]
fn a_toy_subshell() {
    every_row(
        "subshell",
        "subshell.lu",
        &plain,
        "subshell: the child's own TERMINATE ended it: 143; the parent's trap held: true\n\
         subshell: a program run in the child: 3\n\
         subshell: QUIT stays ignored in the child: 0\n\
         rc=0\n",
    );
}

/// The inventory's allocator row, a control and black box: the HOST C
/// library's allocator across a fork made while three other threads are
/// inside it (`fixtures/fork/mallocfork.c`, 300 forks). The runtime does not
/// lean on the answer — it forks only with every thread of its own at rest
/// in the kernel, none in the allocator — so the line is REPORTed, never
/// held; it says what a protocol without the hold would have stood on
/// (kasumi, glibc 2.39 in ubuntu:24.04: 500 of 500 children ran their own
/// malloc). Built by the runner's `cc` — static on linux, so the binary
/// carries the runner's C library into the container — and no `cc` skips
/// loudly.
#[cfg(unix)]
#[test]
fn the_host_allocator_across_a_fork_a_control() {
    let Some(live) = Live::new("mallocfork") else {
        return;
    };
    let src = fixture("mallocfork.c");
    let exe = live.dir.join("mallocfork");
    let mut cc = Command::new("cc");
    cc.arg("-O2").arg("-o").arg(&exe).arg(&src).arg("-lpthread");
    if cfg!(target_os = "linux") {
        cc.arg("-static");
    }
    match cc.output() {
        Ok(o) if o.status.success() => {}
        Ok(o) => {
            lane_exit::absent(
                lane_exit::Scope::Whole,
                "cc",
                &format!(
                    "the allocator control did not build: {}",
                    String::from_utf8_lossy(&o.stderr).trim()
                ),
            );
            return;
        }
        Err(e) => {
            lane_exit::absent(
                lane_exit::Scope::Whole,
                "cc",
                &format!("no cc for the allocator control: {e}"),
            );
            return;
        }
    }
    let out = live.sh(&format!("{} 300", live.at("mallocfork")));
    let stdout = String::from_utf8_lossy(&out.stdout);
    report(&format!(
        "REPORT the host allocator across a fork ({}): {} || {}",
        std::env::consts::OS,
        stdout.trim(),
        String::from_utf8_lossy(&out.stderr).trim()
    ));
    assert!(
        stdout.starts_with("mallocfork: 300 forks while 3 threads malloc: "),
        "the control ran: {stdout:?}"
    );
}

/// The inventory's thread census (`[os.proc.fork.note]`) and the child's
/// one thread: a program that names the hub and a parking net call counts
/// its threads by the host at each state — printed for the record, since a
/// pool's size is the host's cpus — and the forked child is held to ONE
/// thread at the return, its drain thread made by its first listen and its
/// reactor thread by its first park (one more each).
#[cfg(unix)]
#[test]
fn the_child_is_one_thread() {
    let Some(live) = Live::new("census") else {
        return;
    };
    let entry = fixture("census.lu");
    for (row, prog) in rows(&live, &entry, "census", "census") {
        let out = live.sh(&format!("{prog}; echo rc=$?"));
        let stdout = String::from_utf8_lossy(&out.stdout).replace('\r', "");
        report(&format!(
            "REPORT census.lu {row} ({}): {} || {}",
            std::env::consts::OS,
            stdout.replace('\n', " | "),
            String::from_utf8_lossy(&out.stderr).replace('\n', " | ")
        ));
        let count = |what: &str| -> i64 {
            stdout
                .lines()
                .find_map(|l| l.strip_prefix(what))
                .and_then(|n| n.trim().parse().ok())
                .unwrap_or_else(|| panic!("census.lu {row}: no `{what}` line: {stdout:?}"))
        };
        assert_eq!(
            count("census: child threads "),
            1,
            "census.lu {row}: {stdout:?}"
        );
        assert_eq!(
            count("census: the child after its first listen: "),
            2,
            "census.lu {row}: {stdout:?}"
        );
        assert_eq!(
            count("census: the child after its first park: "),
            3,
            "census.lu {row}: {stdout:?}"
        );
        // wolf-lang#1396: the set is made before `main`, its thread at the
        // first park, so main and the hub's drain thread (3 until then).
        assert_eq!(
            count("census: main, the hub and the set made before main, no task: "),
            2,
            "census.lu {row}: {stdout:?}"
        );
        assert!(stdout.ends_with("rc=0\n"), "census.lu {row}: {stdout:?}");
    }
}
