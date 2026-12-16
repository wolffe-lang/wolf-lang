//! s60b — a stack overflow inside a spawned task reports in wolf's
//! voice and exits with the trap-discipline number, on every host the
//! task layer runs on: the guard-page reporter (a SIGSEGV/SIGBUS
//! handler on linux/macOS, a vectored exception handler answering
//! `STATUS_STACK_OVERFLOW` on windows) prints
//! `wolf-rt: stack overflow in task '<name>'` and exits 134. Before
//! s60b a windows binary died as `0xC00000FD` with no words — the s60a
//! ledger's named gap, now a measured claim.
//!
//! The overflow is genuine recursion in COMPILED wolf code (no runtime
//! test hook): a non-tail call that can never return, run inside a
//! spawned task so the report names it. Hosts the native tier refuses
//! skip loudly (the s59 pattern).

mod lane_exit;

use std::path::{Path, PathBuf};
use std::process::Command;

fn wolf() -> &'static str {
    lane_exit::wolf()
}

/// Unbounded non-tail recursion inside a task. The `+ 1` after the
/// call keeps the frame live (no tail-call shape to optimize away);
/// the depth parameter keeps the compiler from proving anything about
/// the call's result.
const OVERFLOW_IN_TASK: &str = "\
fn deep(n: int) -> int {
    if n < 0 { 0 } else { deep(n + 1) + 1 }
}

fn main() -> int {
    scope s {
        s.spawn(fn() {
            let x = deep(0)
            print(\"unreachable: {x}\")
        })
    }
    0
}
";

fn build_fixture(case: &str, src: &str) -> Option<PathBuf> {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(case);
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("mkdir");
    let entry = dir.join("prog.lu");
    std::fs::write(&entry, src).expect("write fixture");
    let exe = dir.join(format!("prog{}", std::env::consts::EXE_SUFFIX));
    let out = Command::new(wolf())
        .arg("build")
        .arg(&entry)
        .arg("-o")
        .arg(&exe)
        .output()
        .expect("wolf runs");
    if lane_exit::skipped(&out, lane_exit::Machine::Native, "wolf build") {
        eprintln!(
            "SKIP: environment cannot link native binaries: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
        return None;
    }
    match out.status.code() {
        Some(0) => Some(exe),
        other => panic!(
            "wolf build failed (exit {other:?}): {}",
            String::from_utf8_lossy(&out.stderr)
        ),
    }
}

#[test]
fn stack_overflow_in_a_task_reports_in_wolfs_voice_and_exits_134() {
    let Some(exe) = build_fixture("stack_overflow_task", OVERFLOW_IN_TASK) else {
        return;
    };
    let run = Command::new(&exe).output().expect("run");
    let stderr = String::from_utf8_lossy(&run.stderr);
    let stdout = String::from_utf8_lossy(&run.stdout);
    assert_eq!(
        run.status.code(),
        Some(134),
        "the trap-discipline exit (D70: one number on every native host); \
         stderr: {stderr} stdout: {stdout}"
    );
    // The task's name is the lowering's entry symbol for the spawned
    // closure (`main.task0.entry` today) — the report names it.
    assert!(
        stderr.contains("wolf-rt: stack overflow in task 'main.task0.entry'"),
        "the report names the task; stderr: {stderr}"
    );
    assert!(
        !stdout.contains("unreachable"),
        "the task ran past its overflow: {stdout}"
    );
}

// ---- wolf-lang#1280: a frame larger than the guard --------------------
//
// `[conf.trap.stack]`: exhausting a native thread's stack is
// `stack-overflow`, reported from the alternate stack with exit 134, on the
// main thread and on task threads. The runtime reports a fault inside the
// thread's guard (one page below the main thread's stack, 64 KiB below a
// task's). A frame larger than that guard, made with one move of the
// stack pointer and first touched at its bottom, could put its first touch
// BELOW the guard: then the fault is not the guard's, and the process died
// by SIGSEGV with nothing on standard error. Where the frame ends relative
// to the guard depends on where the stack does, so each row runs its
// program at every stack size in one frame's worth of page steps: a frame
// that can leap the guard does so at some of them. A small frame and the
// release tier (whose locals fold away) are the controls.

/// `deep` declares `locals` int locals and then recurses, not as a tail
/// call, so every level keeps its frame; `main` runs it on the main thread
/// or in a task. The issue's reproducer, generated.
#[cfg(unix)]
fn deep_program(locals: usize, in_task: bool) -> String {
    let mut s =
        String::from("fn deep(n: int) -> int {\n    if n == 0 {\n        return 0\n    }\n");
    s.push_str("    let v0 = n + 1\n");
    for i in 1..locals {
        s.push_str(&format!("    let v{i} = v{} + 1\n", i - 1));
    }
    s.push_str("    let r = deep(n - 1)\n");
    s.push_str(&format!(
        "    r - v{} + v0 + {} - n\n}}\n\n",
        locals - 1,
        locals - 1
    ));
    if in_task {
        s.push_str(
            "fn main() -> int {\n    print(\"start\")\n    scope s {\n        s.spawn(fn() {\n            \
             let r = deep(10000000)\n            print(\"end {r}\")\n        })\n    }\n    0\n}\n",
        );
    } else {
        s.push_str(
            "fn main() -> int {\n    print(\"start\")\n    let r = deep(10000000)\n    \
             print(\"end {r}\")\n    0\n}\n",
        );
    }
    s
}

/// A `REPORT` line for the log even when the test passes: the process's
/// own standard error, past libtest's capture.
#[cfg(unix)]
fn report(line: &str) {
    use std::io::Write as _;
    let mut err = std::io::stderr().lock();
    let _ = writeln!(err, "{line}");
    let _ = err.flush();
}

/// The tier's binary of `src`, or `None` where the host cannot build it
/// (counted by `lane_exit`).
#[cfg(unix)]
fn build_tier(case: &str, src: &str, release: bool) -> Option<PathBuf> {
    let tier = if release { "release" } else { "native" };
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("{case}-{tier}"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("mkdir");
    let entry = dir.join("prog.lu");
    std::fs::write(&entry, src).expect("write fixture");
    let exe = dir.join("prog");
    let mut cmd = Command::new(wolf());
    cmd.arg("build")
        .arg(&entry)
        .arg("-o")
        .arg(&exe)
        .arg("--no-cache");
    if release {
        cmd.arg("--release");
    }
    let out = cmd.output().expect("wolf runs");
    if lane_exit::skipped(&out, lane_exit::Machine::tier(release), "wolf build") {
        eprintln!(
            "SKIP: environment cannot build the {tier} tier: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
        return None;
    }
    assert_eq!(
        out.status.code(),
        Some(0),
        "wolf build ({tier}) failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    Some(exe)
}

#[cfg(unix)]
fn page_size() -> usize {
    // SAFETY: sysconf is always callable.
    (unsafe { libc::sysconf(libc::_SC_PAGESIZE) }).max(4096) as usize
}

/// Run `exe` at each stack size of the sweep: the main thread's
/// (`ulimit -s`, KiB) or a task's (`WOLF_TASK_STACK`, bytes). Answers the
/// sizes at which the run was NOT `exit 134` with a `wolf-trap:
/// stack-overflow` line, each with what it was.
#[cfg(unix)]
fn sweep(exe: &Path, in_task: bool, sizes: &[usize]) -> Vec<String> {
    let mut misses = Vec::new();
    for &size in sizes {
        let mut cmd = Command::new("/bin/sh");
        if in_task {
            cmd.env("WOLF_TASK_STACK", size.to_string())
                .args(["-c", "ulimit -c 0; exec \"$1\"", "sh"])
                .arg(exe);
        } else {
            cmd.env_remove("WOLF_TASK_STACK")
                .args([
                    "-c",
                    "ulimit -c 0; ulimit -s \"$1\" || exit 90; exec \"$2\"",
                    "sh",
                ])
                .arg((size / 1024).to_string())
                .arg(exe);
        }
        let out = cmd.output().expect("the program runs");
        let stderr = String::from_utf8_lossy(&out.stderr);
        let stdout = String::from_utf8_lossy(&out.stdout);
        let reported = out.status.code() == Some(134)
            && stderr.lines().any(|l| l == "wolf-trap: stack-overflow")
            && !stdout.contains("end ");
        if !reported {
            use std::os::unix::process::ExitStatusExt as _;
            misses.push(format!(
                "{} {}: exit {:?} signal {:?} stderr {:?}",
                if in_task { "task stack" } else { "ulimit -s" },
                if in_task { size } else { size / 1024 },
                out.status.code(),
                out.status.signal(),
                stderr.lines().next().unwrap_or("")
            ));
        }
    }
    misses
}

/// One row: `locals` int locals, on the main thread or in a task, native
/// and release, at every size of a sweep one frame's worth wide in page
/// steps. The frame's native size bounds the sweep: `frame_kib` is its
/// estimate (8 bytes a local, rounded up generously).
#[cfg(unix)]
fn every_size_reports(case: &str, locals: usize, in_task: bool) {
    let page = page_size();
    let frame = (locals * 8).next_multiple_of(page) + page;
    let steps = frame / page;
    let sizes: Vec<usize> = if in_task {
        (0..=steps).map(|k| (1 << 20) + k * page).collect()
    } else {
        (0..=steps).map(|k| (2 << 20) + k * page).collect()
    };
    let src = deep_program(locals, in_task);
    let mut failed = Vec::new();
    for release in [false, true] {
        let tier = if release { "release" } else { "native" };
        let Some(exe) = build_tier(case, &src, release) else {
            continue;
        };
        let misses = sweep(&exe, in_task, &sizes);
        report(&format!(
            "REPORT {case} {tier}: {} of {} stack sizes reported stack-overflow (page {page})",
            sizes.len() - misses.len(),
            sizes.len()
        ));
        for m in &misses {
            report(&format!("REPORT {case} {tier} miss: {m}"));
        }
        if !misses.is_empty() {
            failed.push(format!(
                "{tier}: {} of {} sizes: {misses:?}",
                misses.len(),
                sizes.len()
            ));
        }
    }
    assert!(
        failed.is_empty(),
        "{case}: every stack exhaustion must report `wolf-trap: stack-overflow` and exit 134 \
         ([conf.trap.stack]); a frame larger than the guard leapt it:\n{}",
        failed.join("\n")
    );
}

/// wolf-lang#1280: a native frame of about 128 KiB, recursing on the main
/// thread. Red until frames larger than a page are probed: at most stack
/// sizes the first touch lands below the one-page guard.
#[cfg(unix)]
#[test]
fn a_large_frame_exhausting_main_reports_at_every_stack_size() {
    every_size_reports("s1280_large_main", 16384, false);
}

/// wolf-lang#1280: the same frame in a task, whose guard is 64 KiB. Not a
/// predicted red: on linux x86-64 before the probes it reported at all but
/// one size in four sweeps of 34 (that one died by SIGSEGV with nothing
/// said), so whether it misses depends on more than the size. It holds the
/// task half of the clause.
#[cfg(unix)]
#[test]
fn a_large_frame_exhausting_a_task_reports_at_every_stack_size() {
    every_size_reports("s1280_large_task", 16384, true);
}

/// The control: a frame of a few words never leaps a guard, on the main
/// thread, before and after.
#[cfg(unix)]
#[test]
fn a_small_frame_exhausting_main_reports_at_every_stack_size() {
    every_size_reports("s1280_small_main", 16, false);
}

/// The control in a task.
#[cfg(unix)]
#[test]
fn a_small_frame_exhausting_a_task_reports_at_every_stack_size() {
    every_size_reports("s1280_small_task", 16, true);
}
