//! wolf-lang#835 (`[os.net.connect.start]`): a connect that does not wait.
//!
//! `net_connect_start(addr, port_number)` begins one connect to one numeric
//! address and answers a handle at once; `net_connect_finish(fd)` says how it
//! ended, `busy` while it has not. `net_wait` answers a started handle when
//! the finish would not be `busy`.
//!
//! The rows run on the checked machine, native and release with one verdict
//! and stdout: the three corpus rows, and on unix the rows that need a dial
//! the kernel holds (a listener whose backlog is full; windows refuses such
//! a dial, and serves no start). No row leaves this host. The first of them
//! is what the calls are for: one loop with no task serves a client while a
//! dial that nobody answers is under way. lupin has no such builtin and is
//! not a machine here. A run past its deadline is killed by its own child
//! handle and FAILS; a test no machine ran FAILS too.
mod lane_exit;

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

const MACHINES: [&str; 3] = ["--checked", "--native", "--release"];

/// Far past any honest run (the longest waits for one or two resent
/// handshakes), short of a dial that waits for the host's own timeout.
const LIMIT: Duration = Duration::from_secs(60);

/// A line a passing test still shows: written to stderr's handle directly,
/// past the harness's capture, so every SKIP and RAN line can be counted.
fn loud(line: &str) {
    use std::io::Write as _;
    let _ = writeln!(std::io::stderr().lock(), "{line}");
}

fn corpus(row: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../corpus/net")
        .join(row)
}

/// A fixture of this file's own as `main.lu` in a scratch directory.
fn stage(name: &str) -> PathBuf {
    let src = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/net_connect_start")
        .join(format!("{name}.lu"));
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("net_connect_start")
        .join(name);
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("mkdir");
    let entry = dir.join("main.lu");
    std::fs::copy(&src, &entry).expect("stage the fixture");
    entry
}

/// Wait for `child` until `LIMIT`; past it the child is killed by its own
/// handle. `None` is that stall.
fn finish(mut child: Child) -> (Option<Output>, Duration) {
    let t0 = Instant::now();
    loop {
        if child.try_wait().expect("try_wait").is_some() {
            break;
        }
        if t0.elapsed() > LIMIT {
            let _ = child.kill();
            let _ = child.wait();
            return (None, t0.elapsed());
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let status = child.wait().expect("wait");
    let elapsed = t0.elapsed();
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    if let Some(mut o) = child.stdout.take() {
        let _ = o.read_to_end(&mut stdout);
    }
    if let Some(mut e) = child.stderr.take() {
        let _ = e.read_to_end(&mut stderr);
    }
    (
        Some(Output {
            status,
            stdout,
            stderr,
        }),
        elapsed,
    )
}

/// One machine's record: `Ok(None)` when the host cannot run that tier (a
/// loud SKIP, allowed only when `WOLF_TEST_SKIP` names it), `Err` for a stall
/// or a run with no record.
fn conform(entry: &Path, machine: &str) -> Result<Option<serde_json::Value>, String> {
    let child = Command::new(lane_exit::wolf())
        .args(["conform-run", "--json", machine])
        .arg(entry)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("run wolf");
    let what = format!("{machine} {}", entry.display());
    let (out, elapsed) = finish(child);
    let Some(out) = out else {
        return Err(format!("{what}: no answer in {elapsed:?} (a stall)"));
    };
    if machine != "--checked" && lane_exit::skipped(&out, machine, machine) {
        loud(&format!(
            "SKIP: {what}: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
        return Ok(None);
    }
    if !out.status.success() {
        return Err(format!(
            "{what}: {} {}",
            out.status,
            String::from_utf8_lossy(&out.stderr)
        ));
    }
    serde_json::from_slice(&out.stdout)
        .map(Some)
        .map_err(|e| format!("{what}: {e}: {}", String::from_utf8_lossy(&out.stdout)))
}

/// `verdict` and `stdout` from every machine; each runs before the verdict,
/// so a red run reports each one's answer (`REPORT` lines).
fn answers(entry: &Path, verdict: &str, stdout: &str) {
    let mut wrong = Vec::new();
    let mut ran = 0;
    for machine in MACHINES {
        match conform(entry, machine) {
            Err(why) => {
                eprintln!("REPORT {why}");
                wrong.push(why);
            }
            Ok(None) => {}
            Ok(Some(rec)) => {
                ran += 1;
                eprintln!(
                    "REPORT {machine} {}: {} {}",
                    entry.display(),
                    rec["verdict"],
                    rec["stdout_inline"]
                );
                if rec["verdict"] != verdict || rec["stdout_inline"] != stdout {
                    wrong.push(format!("{machine}: {rec}"));
                }
            }
        }
    }
    loud(&format!(
        "RAN {} on {ran} of {} machines",
        entry.display(),
        MACHINES.len()
    ));
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    assert!(ran > 0, "no machine ran {}", entry.display());
}

#[test]
fn one_loop_makes_a_connection_and_uses_it() {
    answers(
        &corpus("connect_start_ok.lu"),
        "exit(0)",
        "made: true\nreply: echo: howl\n",
    );
}

#[test]
fn a_refusal_is_the_finishs_and_is_kept() {
    answers(
        &corpus("connect_start_refused.lu"),
        "exit(0)",
        "first: refused\nagain: refused\nclosed: io\n",
    );
}

#[test]
fn anything_but_a_numeric_address_and_a_port_is_invalid() {
    answers(
        &corpus("connect_start_invalid.lu"),
        "exit(0)",
        "name: invalid\nempty: invalid\nbrackets: invalid\nscope: invalid\n\
         port in the address: invalid\nport 0: invalid\nport 65536: invalid\n\
         port -1: invalid\nfinish a forged handle: io\nfinish a listener: io\n",
    );
}

/// The row the calls exist for.
#[cfg(unix)]
#[test]
fn a_loop_is_not_held_by_a_dial_nobody_answers() {
    answers(
        &stage("not_held"),
        "exit(0)",
        "held true starts at once true\nserved ping pong\n\
         dial ready false finish busy\nclosed at once true finish io\n",
    );
}

#[cfg(unix)]
#[test]
fn a_held_dial_is_made_once_the_listener_accepts() {
    answers(
        &stage("late"),
        "exit(0)",
        "held true busy\nready true made\nread howl\n",
    );
}

/// The one rule `net_wait` gained, asked in each state of a dial.
#[cfg(unix)]
#[test]
fn a_started_handle_is_ready_when_the_finish_would_not_be_busy() {
    answers(
        &stage("wait_rule"),
        "exit(0)",
        "under way: not ready not ready busy\nbeside a ready handle: true\n\
         made: ready ready made\nfinished, nothing to read: not ready\n\
         finished, a byte to read: ready\nrefused: ready refused ready refused\n",
    );
}

#[cfg(unix)]
#[test]
fn a_dial_under_way_is_no_stream() {
    answers(
        &stage("unfinished"),
        "exit(0)",
        "held true\nnumber 0\nio read\nio read_bytes\nio read_bytes_until\n\
         io write\nio write_bytes\nio write_some\nio accept\nio port\n\
         io deadline\nio nodelay\nio spawn_fds\nstill busy\nlistener io\n\
         made stream io\n",
    );
}

#[cfg(unix)]
#[test]
fn the_readiness_set_answers_a_dial_when_it_has_ended() {
    answers(
        &stage("ready"),
        "exit(0)",
        "under way neither busy\nmade both made\nrefused both refused\n",
    );
}

#[cfg(unix)]
#[test]
fn a_wait_on_a_dial_lets_other_tasks_run() {
    answers(&stage("tasks"), "exit(0)", "echo: howl\n");
}
