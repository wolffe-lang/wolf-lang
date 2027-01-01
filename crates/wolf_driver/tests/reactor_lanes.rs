//! s239 (wolf-lang#750, #751) — a park at the descriptor limit, on every
//! machine. `[os.net.reactor]`, `[os.fs.error]`.
//!
//! Until s239 the native runtime made its readiness set (`epoll_create1`
//! and an `eventfd` on linux, a `kqueue` on macOS) at the first call that
//! parked, and ASSERTED that the host gave it. A process that had used
//! its descriptors up before it first parked ended there: a panic in a
//! function that cannot unwind, SIGABRT, after the program's own lines
//! had run (lobo 0.1.2 and 0.1.3 could be ended by a client this way,
//! lobo#90). `os_signal_wait_fd` did the same with its wake pipe. Now a
//! program that names a parking net call makes the set before `main`,
//! and a refusal there is one stderr line and exit 71; a park asks the
//! host for nothing it can refuse with an abort.
//!
//! Every program here runs with ITS OWN descriptor limit lowered
//! (`setrlimit` in the child between fork and exec), never the test
//! runner's and never the host's. Machines: the native and release
//! binaries `wolf build` made — plain, and on linux again under
//! `taskset` on four of the allocation (wolf-lang#570; `test_cpus`,
//! #925) — the checked machine under
//! `conform-run --checked` and lupin under `conform-run`.
//!
//! lupin 0.1.52 and 0.1.53 (0.2.30's pairing) predated the mirror: their
//! net family did not set `os_error()` (#751's lupin half), and their
//! answers were pinned by version and release commit as pre-mirror
//! (s180's design). 0.1.54 (0.2.31's pairing) carries it, measured. lupin refuses `os_signal_wait_fd` BY
//! NAME on every version — ruling #73's R6 (it admits no `unsafe` and
//! std has no `poll`) — so `unsupported` is its ruled answer there, not
//! a pre-mirror one.

//!
//! s243 (wolf-lang#763, `[os.signal.hub]`): the signal hub (two pipes
//! and a drain thread) the same way. Until s243 the first
//! `os_signal_listen` or `os_signal_wait` made it and asserted, so a
//! process at its descriptor limit ended at its first listen. Now a
//! program that names a call which makes the hub makes it before `main`
//! (a refusal is the same line's twin and exit 71). lupin has no signal
//! family and refuses `os_signal_listen` by name.

#![cfg(unix)]

mod lane_exit;
mod test_cpus;

use std::io::{BufRead as _, BufReader};
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

fn wolf() -> &'static str {
    lane_exit::wolf()
}

/// The descriptor limit the at-limit witnesses run under: room for the
/// standard streams, the loader, a listener and a connected pair, and
/// a table the program then fills itself.
const LIMIT: u64 = 32;

/// The lupin releases that predate #751's mirror, each with the commit
/// its release archive reports. Empty since the 0.2.31 pairing: 0.1.54
/// (r36) carries it (wolf-interp is76, #250), measured; 0.1.52 (digest
/// f5194b74…, `025428b`) and 0.1.53 (digest 5db55332…, `7896edd`) left
/// `os_error()` at 0 after the refused accept.
const PRE_MIRROR_LUPIN: &[(&str, Option<&str>)] = &[];

/// The releases that refuse a relative `fs_open` on macOS once every
/// descriptor is in use (wolf-interp#347): `getcwd` needs a free descriptor
/// there, and lupin asks it at each open. Another release answers the rows.
const NO_CWD_AT_THE_LIMIT: &[&str] = &["0.1.59", "0.1.64", "0.1.65"];

/// Whether `l` is that refusal, which ends the program before the call the
/// row is about. From a release named above, on macOS, nothing else will do.
fn refused_the_open(l: &Obs) -> bool {
    if !cfg!(target_os = "macos") || !NO_CWD_AT_THE_LIMIT.contains(&l.version.as_str()) {
        return false;
    }
    assert_eq!(l.verdict, "unsupported", "lupin (wolf-interp#347): {l:?}");
    assert!(
        l.unsupported.contains("fs_open")
            && l.unsupported
                .contains("could not read the working directory"),
        "lupin (wolf-interp#347): {l:?}"
    );
    println!("lupin {} ({}): {}", l.version, l.commit, l.unsupported);
    true
}

fn fixture(name: &str) -> PathBuf {
    let p = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/reactor")
        .join(name);
    assert!(p.is_file(), "fixture missing: {}", p.display());
    p
}

/// A working directory of the test's own: the witnesses write a scratch
/// file relative to their cwd.
fn scratch(test: &str) -> PathBuf {
    let d = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join("reactor_lanes")
        .join(test);
    std::fs::create_dir_all(&d).expect("scratch dir");
    d
}

/// `cmd` run in `dir` with the CHILD's descriptor limit lowered to `n`
/// (the hard limit left alone): the test runner's own limit never moves.
fn limited(mut cmd: Command, dir: &Path, n: u64) -> Output {
    cmd.current_dir(dir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // SAFETY: between fork and exec the closure makes two system calls
    // and touches nothing else.
    unsafe {
        cmd.pre_exec(move || {
            let mut r = libc::rlimit {
                rlim_cur: 0,
                rlim_max: 0,
            };
            if libc::getrlimit(libc::RLIMIT_NOFILE, &mut r) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            r.rlim_cur = (n as libc::rlim_t).min(r.rlim_max);
            if libc::setrlimit(libc::RLIMIT_NOFILE, &r) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    cmd.output().expect("the witness runs")
}

/// The native or release binary of `entry`. A compile error FAILS the
/// gate; `None` is a host that cannot build the tier (loud).
fn build(entry: &Path, dir: &Path, release: bool) -> Option<PathBuf> {
    let stem = entry.file_stem().unwrap().to_string_lossy();
    let exe = dir.join(format!(
        "{stem}-{}",
        if release { "release" } else { "native" }
    ));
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
    if lane_exit::skipped(&out, lane_exit::Machine::tier(release), "wolf build") {
        eprintln!(
            "SKIP: environment cannot build the {} tier: {}",
            if release { "release" } else { "native" },
            stderr.trim()
        );
        return None;
    }
    assert!(out.status.success(), "wolf build failed: {stderr}");
    Some(exe)
}

/// The cpu sets the compiled witnesses run on: all cores, and on linux
/// four of the allocation (wolf-lang#570, `test_cpus`) — never skipped
/// there.
fn cpu_sets(test: &str) -> Vec<Option<test_cpus::Pin>> {
    if cfg!(target_os = "linux") {
        vec![None, Some(test_cpus::pin_required(4, test))]
    } else {
        eprintln!("NOTE: no cpu-affinity tool on this host; the witnesses run on all cores only");
        vec![None]
    }
}

fn compiled(exe: &Path, set: Option<&test_cpus::Pin>) -> Command {
    match set {
        Some(pin) => pin.command(exe),
        None => Command::new(exe),
    }
}

#[derive(Debug)]
struct Obs {
    verdict: String,
    stdout: String,
    version: String,
    commit: String,
    /// The record's `x-unsupported` text: what a refusal by name names.
    unsupported: String,
}

fn parse_obs(out: &Output, what: &str) -> Obs {
    let rec: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
        panic!(
            "{what} record parses: {e}\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        )
    });
    Obs {
        verdict: rec["verdict"].as_str().unwrap_or("").to_string(),
        stdout: rec["stdout_inline"].as_str().unwrap_or("").to_string(),
        version: rec["impl_version"].as_str().unwrap_or("").to_string(),
        commit: rec["commit"].as_str().unwrap_or("").to_string(),
        unsupported: rec["x-unsupported"].as_str().unwrap_or("").to_string(),
    }
}

/// The checked machine's record for `entry`, run under `n` descriptors.
fn checked(entry: &Path, dir: &Path, n: u64) -> Obs {
    let mut cmd = Command::new(wolf());
    cmd.arg("conform-run")
        .arg(entry)
        .arg("--checked")
        .arg("--json");
    let out = limited(cmd, dir, n);
    assert!(
        out.status.success(),
        "conform-run --checked failed on {}: {}",
        entry.display(),
        String::from_utf8_lossy(&out.stderr)
    );
    parse_obs(&out, "the checked machine's")
}

/// lupin's record, or `None` when this box has no sibling.
/// `WOLF_PAIRING_REQUIRE_SIBLING` is the linux CI job saying one was
/// arranged here: an absent sibling is then a failure.
fn lupin(entry: &Path, dir: &Path, n: u64) -> Option<Obs> {
    let lupin = lane_exit::lupin(lane_exit::Scope::Part)?;
    let mut cmd = Command::new(&lupin);
    cmd.arg("conform-run").arg(entry).arg("--json");
    let out = limited(cmd, dir, n);
    Some(parse_obs(&out, "lupin's"))
}

fn pre_mirror(o: &Obs) -> bool {
    PRE_MIRROR_LUPIN
        .iter()
        .any(|(v, c)| *v == o.version && c.is_none_or(|c| o.commit.starts_with(c)))
}

/// The line of `stdout` that starts with `key ` — its remainder.
fn line<'a>(stdout: &'a str, key: &str, what: &str) -> &'a str {
    stdout
        .lines()
        .find_map(|l| l.strip_prefix(&format!("{key} ")))
        .unwrap_or_else(|| panic!("{what}: no `{key}` line in:\n{stdout}"))
}

/// `full held=N errno=24`: the host refused an open with EMFILE after
/// at least one open.
fn assert_full(stdout: &str, what: &str) {
    let full = line(stdout, "full", what);
    let held: i64 = full
        .split_whitespace()
        .find_map(|w| w.strip_prefix("held="))
        .and_then(|n| n.parse().ok())
        .unwrap_or_else(|| panic!("{what}: unreadable full line `{full}`"));
    assert!(held > 0, "{what}: the table was not filled: `{full}`");
    assert!(
        full.ends_with(&format!("errno={}", libc::EMFILE)),
        "{what}: the refusal was not EMFILE: `{full}`"
    );
}

/// `park_at_limit.lu`'s ruled answer: the park is the budget's
/// `timeout` (the set was made before `main`, so the park asks for
/// nothing), and again once the descriptors are back. The accept on an
/// empty queue at the limit is the HOST's: linux refuses the take
/// before it would block (`io`, EMFILE beside it — #751), macOS answers
/// would-block, so the take waits out its budget (`timeout`, 0) —
/// measured on the runner (`build + test (macos-latest)`, run
/// 38655502222, the native tier; checked and lupin held to it).
/// `accept_errno` is what the machine leaves in `os_error()` after
/// linux's refused accept.
fn assert_park(stdout: &str, accept_errno: i32, what: &str) {
    assert_full(stdout, what);
    let accept = if cfg!(target_os = "linux") {
        format!("row=io errno={accept_errno}")
    } else {
        "row=timeout errno=0".to_string()
    };
    assert_eq!(
        line(stdout, "accept", what),
        accept,
        "{what}: the accept at the limit"
    );
    assert_eq!(
        line(stdout, "park", what),
        "row=timeout errno=0",
        "{what}: the first park at the limit"
    );
    assert_eq!(
        line(stdout, "after", what),
        "row=timeout errno=0",
        "{what}: the park with descriptors back"
    );
}

/// `[os.net.reactor]` R1/R3, `[os.fs.error]` (#751): no machine ends the
/// process at a park at the descriptor limit, and every wolfgang machine
/// answers the same rows and numbers.
#[test]
fn a_park_at_the_descriptor_limit_does_not_end_the_process() {
    let dir = scratch("park");
    let entry = fixture("park_at_limit.lu");
    for release in [false, true] {
        let Some(exe) = build(&entry, &dir, release) else {
            continue;
        };
        for set in cpu_sets("a_park_at_the_descriptor_limit_does_not_end_the_process") {
            let set = set.as_ref();
            let what = format!(
                "{} ({})",
                if release { "release" } else { "native" },
                set.map_or("all cores".to_string(), test_cpus::Pin::label)
            );
            let out = limited(compiled(&exe, set), &dir, LIMIT);
            let stdout = String::from_utf8_lossy(&out.stdout);
            assert_eq!(
                out.status.code(),
                Some(0),
                "{what}: the process did not finish (until s239: SIGABRT at the first park, \
                 `epoll_create1 failed`)\nstdout:\n{stdout}\nstderr:\n{}",
                String::from_utf8_lossy(&out.stderr)
            );
            assert_park(&stdout, libc::EMFILE, &what);
            println!("{what}: {}", stdout.replace('\n', " | "));
        }
    }
    let c = checked(&entry, &dir, LIMIT);
    assert_eq!(c.verdict, "exit(0)", "checked: {c:?}");
    assert_park(&c.stdout, libc::EMFILE, "checked");
    println!("checked: {}", c.stdout.replace('\n', " | "));
    if let Some(l) = lupin(&entry, &dir, LIMIT)
        && !refused_the_open(&l)
    {
        assert_eq!(l.verdict, "exit(0)", "lupin: {l:?}");
        // Pre-mirror: lupin's net family leaves the number alone.
        let n = if pre_mirror(&l) { 0 } else { libc::EMFILE };
        assert_park(&l.stdout, n, &format!("lupin {}", l.version));
        println!(
            "lupin {} ({}): {}",
            l.version,
            l.commit,
            l.stdout.replace('\n', " | ")
        );
    }
}

/// The signal wait at the limit: `io`, never an abort; once the
/// descriptors are back, the file it waits on has a byte (0). With ONE
/// descriptor free (s246, wolf-lang#781) a compiled tier's wait answers
/// (its wake pipe was made before `main`; the duplicate takes the one),
/// and the checked machine's, which makes a pipe per wait, is `io`.
fn assert_wait(stdout: &str, what: &str, one: &str) {
    assert_full(stdout, what);
    assert_eq!(
        line(stdout, "wait", what),
        "row=io",
        "{what}: the wait at the limit"
    );
    assert_eq!(
        line(stdout, "one", what),
        one,
        "{what}: the wait with one descriptor free (s246)"
    );
    assert_eq!(
        line(stdout, "after", what),
        "row=answered value=0",
        "{what}: the wait with descriptors back"
    );
}

/// `[os.net.reactor]` R4: `os_signal_wait_fd` that cannot have the
/// descriptor it waits with answers `io` — with none free on every
/// machine; with one free on the checked machine (its pipe cannot be
/// had), while a compiled tier, whose wake pipe was made before `main`
/// (s246), answers.
#[test]
fn a_signal_wait_at_the_descriptor_limit_is_io() {
    let dir = scratch("wait_fd");
    let entry = fixture("wait_fd_at_limit.lu");
    for release in [false, true] {
        let Some(exe) = build(&entry, &dir, release) else {
            continue;
        };
        for set in cpu_sets("a_signal_wait_at_the_descriptor_limit_is_io") {
            let set = set.as_ref();
            let what = format!(
                "{} ({})",
                if release { "release" } else { "native" },
                set.map_or("all cores".to_string(), test_cpus::Pin::label)
            );
            let out = limited(compiled(&exe, set), &dir, LIMIT);
            let stdout = String::from_utf8_lossy(&out.stdout);
            assert_eq!(
                out.status.code(),
                Some(0),
                "{what}: the process did not finish (until s239: SIGABRT, `signal self-pipe \
                 failed`)\nstdout:\n{stdout}\nstderr:\n{}",
                String::from_utf8_lossy(&out.stderr)
            );
            assert_wait(&stdout, &what, "row=answered value=0");
            println!("{what}: {}", stdout.replace('\n', " | "));
        }
    }
    let c = checked(&entry, &dir, LIMIT);
    assert_eq!(c.verdict, "exit(0)", "checked: {c:?}");
    assert_wait(&c.stdout, "checked", "row=io value=-1");
    println!("checked: {}", c.stdout.replace('\n', " | "));
    if let Some(l) = lupin(&entry, &dir, LIMIT) {
        // Ruling #73 R6: lupin refuses the call by name, on every
        // version — its ruled answer, not a pre-mirror one.
        assert_eq!(
            l.verdict, "unsupported",
            "lupin {} refuses os_signal_wait_fd by name (#73 R6): {l:?}",
            l.version
        );
        println!("lupin {} ({}): {}", l.version, l.commit, l.verdict);
    }
}

/// `[os.net.reactor]` R2: a program that names a parking call and whose
/// host refuses the readiness set never reaches `main` — one line on
/// stderr, exit 71 — while a program that names none starts under the
/// same limit. Linux: four descriptors is the standard streams and one
/// more, so the set (two descriptors there) cannot be had and the
/// loader (which opens and closes one at a time) still can. macOS's set
/// is ONE descriptor (a kqueue) and its loader's needs are not measured
/// here: the refusal is linux's row.
#[test]
fn a_program_that_cannot_make_its_readiness_set_does_not_start() {
    if !cfg!(target_os = "linux") {
        eprintln!(
            "NOTE: the start refusal is measured on linux (macOS's set is one kqueue \
             descriptor; its loader's needs at a four-descriptor limit are not measured)"
        );
        return;
    }
    let dir = scratch("start");
    for release in [false, true] {
        let tier = if release { "release" } else { "native" };
        let Some(park) = build(&fixture("names_park.lu"), &dir, release) else {
            continue;
        };
        let Some(none) = build(&fixture("no_park.lu"), &dir, release) else {
            continue;
        };
        let out = limited(Command::new(&park), &dir, 4);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(
            out.status.code(),
            Some(71),
            "{tier}: names a park, four descriptors: {:?} stderr: {stderr}",
            out.status
        );
        assert!(
            out.stdout.is_empty(),
            "{tier}: `main` ran: {:?}",
            out.stdout
        );
        let lines: Vec<&str> = stderr.lines().collect();
        assert_eq!(lines.len(), 1, "{tier}: one stderr line: {stderr}");
        assert!(
            lines[0].starts_with("wolf: the runtime could not make its readiness set (")
                && lines[0].ends_with("); the program did not start")
                && lines[0].contains(&format!("(os error {})", libc::EMFILE)),
            "{tier}: the line: {stderr}"
        );
        let out = limited(Command::new(&none), &dir, 4);
        assert_eq!(
            (
                out.status.code(),
                String::from_utf8_lossy(&out.stdout).trim()
            ),
            (Some(0), "ready"),
            "{tier}: names no park, four descriptors: stderr {}",
            String::from_utf8_lossy(&out.stderr)
        );
        println!(
            "{tier}: names a park -> 71, `{}`; names none -> 0",
            lines[0]
        );
    }
}

/// Descriptors and threads of a running child, read from `/proc` once
/// it has printed `ready`.
fn at_rest(exe: &Path) -> (usize, usize) {
    let mut child = Command::new(exe)
        .stdout(Stdio::piped())
        .spawn()
        .expect("spawn");
    let mut first = String::new();
    BufReader::new(child.stdout.as_mut().unwrap())
        .read_line(&mut first)
        .expect("the child's first line");
    assert_eq!(first.trim(), "ready");
    let pid = child.id();
    let fds = std::fs::read_dir(format!("/proc/{pid}/fd"))
        .expect("the child's descriptors")
        .count();
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).expect("status");
    let threads = status
        .lines()
        .find_map(|l| l.strip_prefix("Threads:"))
        .and_then(|n| n.trim().parse().ok())
        .expect("Threads");
    assert!(child.wait().expect("wait").success());
    (fds, threads)
}

/// `[os.net.reactor]` R1's cost, D15's rule: a program that names a
/// parking call carries the set (two descriptors on linux) from its
/// start, and no reactor thread until its first park (wolf-lang#1396:
/// until then the thread was started before `main` too, one more thread
/// at rest); a program that names none carries neither, before `main` or
/// after it.
#[test]
fn the_readiness_set_costs_a_program_only_when_it_names_a_park() {
    if !cfg!(target_os = "linux") {
        eprintln!("NOTE: the at-rest counts are read from linux's /proc");
        return;
    }
    let dir = scratch("cost");
    for release in [false, true] {
        let tier = if release { "release" } else { "native" };
        let Some(park) = build(&fixture("names_park.lu"), &dir, release) else {
            continue;
        };
        let Some(none) = build(&fixture("no_park.lu"), &dir, release) else {
            continue;
        };
        let (pf, pt) = at_rest(&park);
        let (nf, nt) = at_rest(&none);
        assert_eq!(
            (pf, pt),
            (nf + 2, nt),
            "{tier}: names a park (fds {pf}, threads {pt}) against names none (fds {nf}, \
             threads {nt})"
        );
        println!("{tier}: names a park fds={pf} threads={pt}; names none fds={nf} threads={nt}");
    }
}

/// `hub_at_limit.lu`'s ruled answer (`[os.signal.hub]`): the hub was
/// made before `main`, so at the limit the listen is ok, the raise is
/// ok, the wait answers the meaning raised, and a listen once the
/// descriptors are back is ok.
fn assert_hub(stdout: &str, what: &str) {
    assert_full(stdout, what);
    for (key, want) in [
        ("listen", "row=ok"),
        ("raise", "row=ok"),
        ("wait", "row=answered value=1"),
        ("after", "row=ok"),
    ] {
        assert_eq!(
            line(stdout, key, what),
            want,
            "{what}: the {key} at the limit"
        );
    }
}

/// `[os.signal.hub]` (s243, #763): no machine ends the process at a
/// listen at the descriptor limit, and every wolfgang machine answers
/// the same rows. lupin refuses `os_signal_listen` by name (it has no
/// signal family).
#[test]
fn a_listen_at_the_descriptor_limit_does_not_end_the_process() {
    let dir = scratch("hub");
    let entry = fixture("hub_at_limit.lu");
    for release in [false, true] {
        let Some(exe) = build(&entry, &dir, release) else {
            continue;
        };
        for set in cpu_sets("a_listen_at_the_descriptor_limit_does_not_end_the_process") {
            let set = set.as_ref();
            let what = format!(
                "{} ({})",
                if release { "release" } else { "native" },
                set.map_or("all cores".to_string(), test_cpus::Pin::label)
            );
            let out = limited(compiled(&exe, set), &dir, LIMIT);
            let stdout = String::from_utf8_lossy(&out.stdout);
            assert_eq!(
                out.status.code(),
                Some(0),
                "{what}: the process did not finish (until s243: SIGABRT at the first listen, \
                 `the signal hub could not be made`)\nstdout:\n{stdout}\nstderr:\n{}",
                String::from_utf8_lossy(&out.stderr)
            );
            assert_hub(&stdout, &what);
            println!("{what}: {}", stdout.replace('\n', " | "));
        }
    }
    let c = checked(&entry, &dir, LIMIT);
    assert_eq!(c.verdict, "exit(0)", "checked: {c:?}");
    assert_hub(&c.stdout, "checked");
    println!("checked: {}", c.stdout.replace('\n', " | "));
    if let Some(l) = lupin(&entry, &dir, LIMIT)
        && !refused_the_open(&l)
    {
        assert_eq!(
            (
                l.verdict.as_str(),
                l.unsupported.contains("os_signal_listen")
            ),
            ("unsupported", true),
            "lupin {} refuses os_signal_listen by name: {l:?}",
            l.version
        );
        println!("lupin {} ({}): {}", l.version, l.commit, l.unsupported);
    }
}

/// `[os.signal.hub]`: a program that names a call which makes the hub,
/// on a host that refuses it, never reaches `main` — one stderr line,
/// exit 71 — while a program that names none starts under the same
/// limit. Linux, at four descriptors (the standard streams and one
/// more: a pipe needs two), as for the readiness set.
#[test]
fn a_program_that_cannot_make_its_signal_hub_does_not_start() {
    if !cfg!(target_os = "linux") {
        eprintln!(
            "NOTE: the start refusal is measured on linux (macOS's loader's needs at a \
             four-descriptor limit are not measured)"
        );
        return;
    }
    let dir = scratch("hub_start");
    for release in [false, true] {
        let tier = if release { "release" } else { "native" };
        let Some(hub) = build(&fixture("names_hub.lu"), &dir, release) else {
            continue;
        };
        let Some(none) = build(&fixture("no_park.lu"), &dir, release) else {
            continue;
        };
        let out = limited(Command::new(&hub), &dir, 4);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(
            out.status.code(),
            Some(71),
            "{tier}: names a hub call, four descriptors: {:?} stderr: {stderr}",
            out.status
        );
        assert!(
            out.stdout.is_empty(),
            "{tier}: `main` ran: {:?}",
            out.stdout
        );
        let lines: Vec<&str> = stderr.lines().collect();
        assert_eq!(lines.len(), 1, "{tier}: one stderr line: {stderr}");
        assert!(
            lines[0].starts_with("wolf: the runtime could not make its signal hub (")
                && lines[0].ends_with("); the program did not start")
                && lines[0].contains(&format!("(os error {})", libc::EMFILE)),
            "{tier}: the line: {stderr}"
        );
        let out = limited(Command::new(&none), &dir, 4);
        assert_eq!(
            (
                out.status.code(),
                String::from_utf8_lossy(&out.stdout).trim()
            ),
            (Some(0), "ready"),
            "{tier}: names no hub call, four descriptors: stderr {}",
            String::from_utf8_lossy(&out.stderr)
        );
        println!(
            "{tier}: names a hub call -> 71, `{}`; names none -> 0",
            lines[0]
        );
    }
}

/// `[os.signal.hub]`'s cost, D15's rule: a program that names a call
/// which makes the hub carries its two pipes (four descriptors) and the
/// drain thread from its start; a program that names none carries
/// neither.
#[test]
fn the_signal_hub_costs_a_program_only_when_it_names_a_hub_call() {
    if !cfg!(target_os = "linux") {
        eprintln!("NOTE: the at-rest counts are read from linux's /proc");
        return;
    }
    let dir = scratch("hub_cost");
    for release in [false, true] {
        let tier = if release { "release" } else { "native" };
        let Some(hub) = build(&fixture("names_hub.lu"), &dir, release) else {
            continue;
        };
        let Some(none) = build(&fixture("no_park.lu"), &dir, release) else {
            continue;
        };
        let (hf, ht) = at_rest(&hub);
        let (nf, nt) = at_rest(&none);
        assert_eq!(
            (hf, ht),
            (nf + 4, nt + 1),
            "{tier}: names a hub call (fds {hf}, threads {ht}) against names none (fds {nf}, \
             threads {nt})"
        );
        println!(
            "{tier}: names a hub call fds={hf} threads={ht}; names none fds={nf} threads={nt}"
        );
    }
}

/// The threads of a running process: linux's `/proc/<pid>/status`, macOS's
/// `ps -M` (a header line, then one line per thread; census.lu's count).
fn threads_of(pid: u32) -> usize {
    if cfg!(target_os = "linux") {
        let status = std::fs::read_to_string(format!("/proc/{pid}/status")).expect("status");
        return status
            .lines()
            .find_map(|l| l.strip_prefix("Threads:"))
            .and_then(|n| n.trim().parse().ok())
            .expect("Threads");
    }
    let out = Command::new("ps")
        .args(["-M", "-p", &pid.to_string()])
        .output()
        .expect("ps -M runs");
    assert!(out.status.success(), "ps -M -p {pid}: {out:?}");
    let text = String::from_utf8_lossy(&out.stdout);
    let lines = text.lines().filter(|l| !l.trim().is_empty()).count();
    assert!(lines >= 2, "ps -M -p {pid} listed no thread:\n{text}");
    lines - 1
}

/// wolf-lang#1396 (`[os.net.reactor]`): the reactor's thread is made at the
/// first park, not before `main`. `first_park.lu` names parking calls, so
/// its set is made before `main`; it does io that never parks (a file
/// written and read, a loopback pair made and written to) and prints
/// `ready`: ONE thread then. Its first park (a 50 ms read on a stream with
/// no data) answers the budget's `timeout`, as it always has, and the
/// thread is there after it: two. Until wolf-lang#1396 the thread was
/// started before `main`, so such a program had two threads from its first
/// instruction. The checked machine and lupin have no reactor thread (they
/// wait in blocking calls with timeouts): their rows are held to the same
/// lines, uncounted.
#[test]
fn a_program_that_does_io_and_never_parks_is_one_thread() {
    let dir = scratch("first_park");
    let entry = fixture("first_park.lu");
    let park = "park row=timeout errno=0 got=abc";
    for release in [false, true] {
        let tier = if release { "release" } else { "native" };
        let Some(exe) = build(&entry, &dir, release) else {
            continue;
        };
        let mut child = Command::new(&exe)
            .current_dir(&dir)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn");
        let pid = child.id();
        let mut out = BufReader::new(child.stdout.take().expect("stdout"));
        let mut first = String::new();
        out.read_line(&mut first).expect("the first line");
        let at_ready = (first.trim() == "ready").then(|| threads_of(pid));
        let mut second = String::new();
        out.read_line(&mut second).expect("the second line");
        let after = (second.trim() == park).then(|| threads_of(pid));
        let mut rest = String::new();
        std::io::Read::read_to_string(&mut out, &mut rest).expect("the rest");
        let st = child.wait_with_output().expect("wait");
        let stderr = String::from_utf8_lossy(&st.stderr);
        assert!(
            st.status.success() && stderr.is_empty(),
            "{tier}: {:?}; lines {first:?} {second:?} {rest:?}; stderr {stderr}",
            st.status
        );
        assert_eq!(
            (first.trim(), second.trim()),
            ("ready", park),
            "{tier}: the program's lines"
        );
        assert_eq!(
            (at_ready, after),
            (Some(1), Some(2)),
            "{tier}: threads at `ready` (io, no park yet) and after the first park \
             (until wolf-lang#1396: two at `ready`, the reactor's thread made before `main`)"
        );
        println!("{tier}: threads at ready 1, after the first park 2; `{park}`");
    }
    let lines = format!("ready\n{park}\n");
    let c = checked(&entry, &dir, 1024);
    assert_eq!(
        (c.verdict.as_str(), c.stdout.as_str()),
        ("exit(0)", lines.as_str()),
        "checked: {c:?}"
    );
    println!("checked: {}", c.stdout.replace('\n', " | "));
    if let Some(l) = lupin(&entry, &dir, 1024) {
        assert_eq!(
            (l.verdict.as_str(), l.stdout.as_str()),
            ("exit(0)", lines.as_str()),
            "lupin: {l:?}"
        );
        println!("lupin {}: {}", l.version, l.stdout.replace('\n', " | "));
    }
}

/// `RUST_MIN_STACK` (std::thread's documented knob: the stack of a thread
/// started without a size of its own, the reactor's among them) at 2^47
/// bytes, more than a 47-bit user address space holds: the host cannot map
/// it, so it refuses the thread. Nothing else in the program is touched.
const NO_STACK: &str = "140737488355328";

/// The ways a witness makes the host refuse the reactor's thread, each for
/// the child alone: the stack above on every host, and on linux a thread
/// limit of 0 (`RLIMIT_NPROC`, counted per user, threads included) set in
/// the child between fork and exec. `None` for the limit where this user is
/// not held to it (a privileged runner): said loudly, and the stack arm
/// still measures.
fn refusals(exe: &Path, dir: &Path) -> Vec<(&'static str, Command)> {
    let mut arms = Vec::new();
    let mut stack = Command::new(exe);
    stack.env("RUST_MIN_STACK", NO_STACK);
    arms.push(("RUST_MIN_STACK=2^47", stack));
    if cfg!(target_os = "linux") {
        let mut probe = no_threads(Command::new("/bin/sh"));
        probe.args(["-c", "/bin/true & wait $!"]);
        let held = probe
            .current_dir(dir)
            .output()
            .is_ok_and(|o| !o.status.success());
        if held {
            arms.push(("RLIMIT_NPROC=0", no_threads(Command::new(exe))));
        } else {
            eprintln!(
                "NOTE: this user is not held to RLIMIT_NPROC here (a privileged runner): the \
                 thread-limit arm is not measured; the stack arm is"
            );
        }
    }
    for (_, c) in &mut arms {
        c.current_dir(dir)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
    }
    arms
}

/// `cmd` with the child's `RLIMIT_NPROC` soft limit at 0 (the hard limit
/// left alone): no new process or thread for it.
fn no_threads(mut cmd: Command) -> Command {
    // SAFETY: between fork and exec the closure makes two system calls
    // and touches nothing else.
    unsafe {
        cmd.pre_exec(|| {
            #[cfg(target_os = "linux")]
            {
                let mut r = libc::rlimit {
                    rlim_cur: 0,
                    rlim_max: 0,
                };
                if libc::getrlimit(libc::RLIMIT_NPROC, &mut r) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                r.rlim_cur = 0;
                if libc::setrlimit(libc::RLIMIT_NPROC, &r) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
            }
            Ok(())
        });
    }
    cmd
}

/// `row=io errno=N` with N the host's refusal (never 0).
fn assert_refused_park(stdout: &str, key: &str, what: &str) -> i64 {
    let l = line(stdout, key, what);
    let n: i64 = l
        .strip_prefix("row=io errno=")
        .and_then(|n| n.parse().ok())
        .unwrap_or_else(|| panic!("{what}: `{key}` is not `row=io errno=N`: `{l}`"));
    assert_ne!(n, 0, "{what}: `{key}` carries no host number");
    n
}

/// wolf-lang#1396 (`[os.net.reactor]`): a park the host will not give the
/// reactor's thread is that call's `io`, the host's number in `os_error()`,
/// and the next park asks again — never an abort, and the program runs on
/// to its end. Until wolf-lang#1396 the thread was started before `main`
/// with the set, so such a program did not start (exit 71, one stderr
/// line). Without the refusal both parks are the budget's `timeout` on
/// every machine; the checked machine and lupin have no reactor thread, so
/// only their control is held.
#[test]
fn a_park_the_host_refuses_a_thread_answers_io() {
    let dir = scratch("no_thread");
    let entry = fixture("park_no_thread.lu");
    let control = "first row=timeout errno=0\nsecond row=timeout errno=0\ndone\n";
    for release in [false, true] {
        let tier = if release { "release" } else { "native" };
        let Some(exe) = build(&entry, &dir, release) else {
            continue;
        };
        let out = Command::new(&exe)
            .current_dir(&dir)
            .output()
            .expect("the control runs");
        assert_eq!(
            (
                out.status.code(),
                String::from_utf8_lossy(&out.stdout).as_ref()
            ),
            (Some(0), control),
            "{tier}: the control: stderr {}",
            String::from_utf8_lossy(&out.stderr)
        );
        for (arm, mut cmd) in refusals(&exe, &dir) {
            let what = format!("{tier} under {arm}");
            let out = cmd.output().expect("the witness runs");
            let stdout = String::from_utf8_lossy(&out.stdout);
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert_eq!(
                out.status.code(),
                Some(0),
                "{what}: the program did not run to its end (until wolf-lang#1396: exit 71, \
                 `could not make its readiness set`)\nstdout:\n{stdout}\nstderr:\n{stderr}"
            );
            assert!(stderr.is_empty(), "{what}: stderr: {stderr}");
            let first = assert_refused_park(&stdout, "first", &what);
            let second = assert_refused_park(&stdout, "second", &what);
            assert!(stdout.ends_with("done\n"), "{what}: {stdout}");
            println!("{what}: first io errno={first}, second io errno={second}, done");
        }
    }
    let c = checked(&entry, &dir, 1024);
    assert_eq!(
        (c.verdict.as_str(), c.stdout.as_str()),
        ("exit(0)", control),
        "checked: {c:?}"
    );
    if let Some(l) = lupin(&entry, &dir, 1024) {
        assert_eq!(
            (l.verdict.as_str(), l.stdout.as_str()),
            ("exit(0)", control),
            "lupin: {l:?}"
        );
    }
}

/// wolf-lang#1248 (`[os.net.reactor]`): a park ended after its handle was
/// closed under it, and after a new socket took its descriptor number and
/// parked on it, must not remove the new park's registration: the new park
/// reads the bytes its peer writes (`new: ready`), never waits out its 10 s
/// budget (`new: timeout`). `reused_number.lu` closes the old park's handle
/// and connects again at once, so the new socket takes the lowest free
/// number, the one the old park is on. The compiled tiers only: the
/// checked machine and lupin have no reactor (their net waits are blocking
/// calls with timeouts), so the registration this guards is not theirs.
#[test]
fn an_ended_park_leaves_the_park_on_its_reused_number() {
    let dir = scratch("reused_number");
    let entry = fixture("reused_number.lu");
    for release in [false, true] {
        let Some(exe) = build(&entry, &dir, release) else {
            continue;
        };
        for set in cpu_sets("an_ended_park_leaves_the_park_on_its_reused_number") {
            let set = set.as_ref();
            let what = format!(
                "{} ({})",
                if release { "release" } else { "native" },
                set.map_or("all cores".to_string(), test_cpus::Pin::label)
            );
            let t0 = std::time::Instant::now();
            let out = limited(compiled(&exe, set), &dir, 1024);
            let took = t0.elapsed();
            let stdout = String::from_utf8_lossy(&out.stdout);
            assert_eq!(
                (out.status.code(), stdout.as_ref()),
                (Some(0), "old: timeout\nnew: ready\n"),
                "{what} after {took:?}: until wolf-lang#1248 the old park's deadline removed the \
                 new park's registration, which then waited out its 10 s budget\nstderr:\n{}",
                String::from_utf8_lossy(&out.stderr)
            );
            println!("{what}: {} in {took:?}", stdout.replace('\n', " | "));
        }
    }
}
