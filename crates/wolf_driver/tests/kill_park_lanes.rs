//! s260 (wolf-lang#683, `[conc.proc.kill]` step 1) — a killed proc
//! parked at any of the runtime's parking sites runs no further user
//! code: no `else` arm, no statement after the park, no caller one frame
//! up; the join answers `killed`.
//!
//! Measured at the control, wolf 0.2.34 (`9da7bdc`, kasumi, in an
//! archlinux container, `docs/s260-the-three-wrong-answers.md`), native
//! and release alike: the reactor's waits (`net_read`, `net_accept`,
//! `net_write`) and the signal hub's (`os_signal_wait`,
//! `os_signal_wait_fds`) came back on their failure arm and ran on; a
//! proc's `join` answered `cancelled` to its `else`; a channel wait and a
//! `select` one frame down returned that frame (the lowered teardown
//! branch) and the caller ran on; `time_sleep_ms` slept its whole
//! duration and the proc ran on after it, the kill waiting it out; a
//! `scope { }` block's join returned into the code after the block. The
//! waits already right were a receive and a `when` in the entry frame.
//! The checked machine and lupin 0.1.55 ran none of it.
//!
//! One fixture per site (`fixtures/kill_park/`), each printing what the
//! clause forbids should the proc run on, and `join: …; kill prompt|slow`
//! from `main` (the kill blocks until the proc is gone). `os_wait` is the
//! site no kill can end — the host's `waitpid` holds the child table —
//! so its proc leaves when the child does and the kill is `slow`
//! (R-s260-2); the checked machine and lupin serialize a host wait with
//! the program, so their proc ends before the kill (`normal`), which is
//! their recorded posture, not a defect. Native runs again under
//! `taskset` on four CPUs of the allocation on linux. Unix only: the `os_wait` row starts the
//! host's `sleep`, and windows' parks are held to the leave by
//! `wolf_rt::task::leave`'s own tests, which run there.

#![cfg(unix)]

mod lane_exit;
mod test_cpus;

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

fn wolf() -> &'static str {
    lane_exit::wolf()
}

const ISSUE: &str = "wolf-lang#683, wolf-lang#1641";

const PROMPT: &str = "join: killed; kill prompt\n";

/// (fixture, the compiled tiers' answer, the checked machine's and
/// lupin's answer).
const ROWS: &[(&str, &str, &str)] = &[
    (
        "net_read",
        "join: killed; the pipe: (nothing on the pipe)\n",
        "join: killed; the pipe: (nothing on the pipe)\n",
    ),
    ("net_read_helper", PROMPT, PROMPT),
    ("net_accept", PROMPT, PROMPT),
    ("net_write", PROMPT, PROMPT),
    ("chan_recv_entry", PROMPT, PROMPT),
    ("chan_recv_helper", PROMPT, PROMPT),
    ("select_helper", PROMPT, PROMPT),
    ("signal_wait", PROMPT, PROMPT),
    ("signal_wait_fds", PROMPT, PROMPT),
    ("sleep", PROMPT, PROMPT),
    ("proc_join", PROMPT, PROMPT),
    ("scope_join", PROMPT, PROMPT),
    ("when_acquire", PROMPT, PROMPT),
    (
        "os_wait",
        "join: killed; kill slow\n",
        "after-park-ran 0\njoin: normal; kill prompt\n",
    ),
    ("par_recv", PROMPT, PROMPT),
    ("par_sleep", PROMPT, PROMPT),
    ("par_nested", PROMPT, PROMPT),
    ("par_in_task", PROMPT, PROMPT),
    ("par_net_read", PROMPT, PROMPT),
    ("par_lock", PROMPT, PROMPT),
    (
        "par_os_wait",
        "join: killed; kill slow\n",
        "element-ran-on 0\nelement-ran-on 0\njoin: killed; kill prompt\n",
    ),
    ("par_fault", FAULT, FAULT),
    ("task_fault", "join: fault\n", "join: fault\n"),
    (
        "pipe_read",
        "join: killed; kill slow\n",
        "after-park-ran late\njoin: normal; kill prompt\n",
    ),
    (
        "pipe_write",
        "join: killed; kill slow\n",
        "after-park-ran\njoin: normal; kill prompt\n",
    ),
    (
        "fifo_open",
        "join: killed; kill slow\n",
        "after-park-ran true\njoin: normal; kill prompt\n",
    ),
    ("par_memory", MEMORY, MEMORY),
    ("export_direct", PROMPT, PROMPT),
];

const FAULT: &str = "join: fault; kill prompt\n";
const MEMORY: &str = "killed 200; grown by less than 64 kB: true\n";

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/kill_park")
        .join(format!("{name}.lu"))
}

fn scratch(name: &str) -> PathBuf {
    let d = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("kill_park_lanes")
        .join(name);
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    std::fs::copy(fixture(name), d.join("main.lu")).unwrap();
    d
}

fn run_in(mut cmd: Command, dir: &Path) -> Output {
    cmd.current_dir(dir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    cmd.output().expect("spawn")
}

/// The environment skip (#550, #571, #1366): `lane_exit` decides; a
/// compile error is never one.
fn unavailable(out: &Output, tier: &str) -> bool {
    lane_exit::skipped(out, tier, tier)
}

fn record_stdout(out: &Output, what: &str) -> String {
    let rec: serde_json::Value = serde_json::from_slice(&out.stdout)
        .unwrap_or_else(|e| panic!("{what} record: {e}: {out:?}"));
    assert_eq!(rec["verdict"], "exit(0)", "{what}: {rec}");
    rec["stdout_inline"].as_str().unwrap_or("").to_string()
}

/// Every lane's answer for one site.
fn every_lane(name: &str, compiled: &str, machine: &str) {
    let dir = scratch(name);
    for tier in ["native", "release"] {
        let mut b = Command::new(wolf());
        b.args(["build", "main.lu", "-o", tier]);
        if tier == "release" {
            b.arg("--release");
        }
        let out = run_in(b, &dir);
        if unavailable(&out, tier) {
            continue;
        }
        assert!(out.status.success(), "{name} {tier} build: {out:?}");
        let run = run_in(Command::new(dir.join(tier)), &dir);
        assert!(run.status.success(), "{name} {tier}: {run:?}");
        assert_eq!(
            String::from_utf8_lossy(&run.stdout),
            compiled,
            "{name} on {tier} ({ISSUE})"
        );
        if tier == "native"
            && let Some(pin) = test_cpus::pin(4, name)
        {
            let run = run_in(pin.command(dir.join(tier)), &dir);
            assert!(
                run.status.success(),
                "{name} under {}: {run:?}",
                pin.label()
            );
            assert_eq!(
                String::from_utf8_lossy(&run.stdout),
                compiled,
                "{name} on native under {} ({ISSUE})",
                pin.label()
            );
        }
    }
    let mut c = Command::new(wolf());
    c.args(["conform-run", "--json", "--checked", "main.lu"]);
    let out = run_in(c, &dir);
    assert!(out.status.success(), "{name} checked: {out:?}");
    assert_eq!(
        record_stdout(&out, "the checked machine"),
        machine,
        "{name} on the checked machine"
    );
    let Some(lupin) = lane_exit::lupin(lane_exit::Scope::Part) else {
        return;
    };
    let mut l = Command::new(lupin);
    l.args(["conform-run", "main.lu", "--json"]);
    let out = run_in(l, &dir);
    if let Some((_, call)) = NOT_ON_LUPIN.iter().find(|(n, _)| *n == name) {
        let rec: serde_json::Value = serde_json::from_slice(&out.stdout)
            .unwrap_or_else(|e| panic!("lupin record: {e}: {out:?}"));
        if rec["verdict"] == "unsupported" {
            let why = rec["x-unsupported"].as_str().unwrap_or("");
            assert!(why.contains(call), "{name} on lupin is refused for {why}");
            return;
        }
    }
    if let Some((_, was)) = FAULTS_ON_LUPIN_0_1_64.iter().find(|(n, _)| *n == name)
        && serde_json::from_slice(&out.stdout).is_ok_and(|rec| version(&rec) <= vec![0, 1, 64])
    {
        assert_eq!(record_stdout(&out, "lupin"), *was, "{name} on lupin");
        return;
    }
    if SIGNAL_SITES.contains(&name) {
        let rec: serde_json::Value = serde_json::from_slice(&out.stdout)
            .unwrap_or_else(|e| panic!("lupin record: {e}: {out:?}"));
        if ends_on_a_proc_refusal(&rec) {
            assert_eq!(rec["verdict"], "unsupported", "{name} on lupin: {rec}");
            let why = rec["x-unsupported"].as_str().unwrap_or("");
            assert!(
                why.contains("`os_signal_listen`"),
                "{name} on lupin is refused for another reason than `os_signal_listen`: {why}"
            );
            return;
        }
    }
    assert_eq!(
        record_stdout(&out, "lupin"),
        machine,
        "{name} on lupin, the reference"
    );
}

/// The two signal sites arm `os_signal_listen` in the proc that parks.
/// lupin declines that call by name: it would need `sigaction`, which its
/// standard library does not have and it admits no `unsafe`. Before
/// lupin 0.1.63 the refusal went to the proc's `join` as an error value,
/// and the run printed the clause's line. From 0.1.63 on, a refusal on a
/// proc's task ends the run `unsupported` (`[conc.proc.exit]`,
/// wolf-interp#228), so lupin's answer at these sites is that refusal.
const SIGNAL_SITES: &[&str] = &["signal_wait", "signal_wait_fds"];

/// A lupin of 0.1.63 or later, by the record's `impl_version` (a branch
/// build's `+dev.<commit>` suffix ignored).
fn ends_on_a_proc_refusal(rec: &serde_json::Value) -> bool {
    let n = version(rec);
    n.len() == 3 && n >= vec![0, 1, 63]
}

/// The three numbers of a record's `impl_version`; empty when it has none.
fn version(rec: &serde_json::Value) -> Vec<u64> {
    let v = rec["impl_version"].as_str().unwrap_or("");
    let base = v.split('+').next().unwrap_or(v);
    base.split('.').filter_map(|p| p.parse().ok()).collect()
}

/// Rows that need a call lupin does not serve (wolf-interp#278): it says so
/// by name.
const NOT_ON_LUPIN: &[(&str, &str)] = &[("par_lock", "fs_lock"), ("fifo_open", "fs_mkfifo")];

/// What lupin up to 0.1.64 answers after a fault in one task of a proc: the
/// others run on, and the join says `killed` (wolf-interp#496). A newer one is held
/// to the specification's answer.
const FAULTS_ON_LUPIN_0_1_64: &[(&str, &str)] = &[
    (
        "par_fault",
        "element-ran-on\nelement-ran-on\nelement-ran-on\njoin: killed; kill prompt\n",
    ),
    ("task_fault", "sibling-ran-on\njoin: killed\n"),
];

#[test]
fn only_lupin_0_1_63_and_later_end_on_the_proc_refusal() {
    let rec = |v: &str| serde_json::json!({ "impl_version": v });
    assert!(!ends_on_a_proc_refusal(&rec("0.1.62")));
    assert!(!ends_on_a_proc_refusal(&rec("0.1.62+dev.72eff3c")));
    assert!(ends_on_a_proc_refusal(&rec("0.1.63")));
    assert!(ends_on_a_proc_refusal(&rec("0.1.63+dev.2becebc")));
    assert!(ends_on_a_proc_refusal(&rec("0.2.0")));
    assert!(!ends_on_a_proc_refusal(&rec("")));
}

macro_rules! site {
    ($test:ident, $name:literal) => {
        #[test]
        fn $test() {
            let (_, compiled, machine) = ROWS
                .iter()
                .find(|(n, _, _)| *n == $name)
                .expect("a row per site");
            every_lane($name, compiled, machine);
        }
    };
}

site!(the_issues_witness_net_read, "net_read");
site!(net_read_one_frame_down, "net_read_helper");
site!(net_accept, "net_accept");
site!(net_write, "net_write");
site!(a_receive_in_the_entry_frame, "chan_recv_entry");
site!(a_receive_one_frame_down, "chan_recv_helper");
site!(a_select_one_frame_down, "select_helper");
site!(os_signal_wait, "signal_wait");
site!(os_signal_wait_fds, "signal_wait_fds");
site!(a_sleep, "sleep");
site!(a_procs_join, "proc_join");
site!(a_scope_join, "scope_join");
site!(a_when_acquisition, "when_acquire");
site!(os_wait_leaves_when_the_child_ends, "os_wait");
site!(a_par_over_a_receive, "par_recv");
site!(a_par_over_a_sleep, "par_sleep");
site!(a_par_in_a_par, "par_nested");
site!(a_par_in_a_task, "par_in_task");
site!(a_par_over_sockets, "par_net_read");
site!(a_par_that_wants_a_file_lock, "par_lock");
site!(a_par_over_children, "par_os_wait");
site!(a_par_with_a_fault, "par_fault");
site!(a_task_with_a_fault, "task_fault");
site!(what_a_killed_par_held_is_freed, "par_memory");
site!(a_read_of_a_pipe, "pipe_read");
site!(a_write_to_a_full_pipe, "pipe_write");
site!(an_open_of_a_fifo, "fifo_open");
site!(an_export_the_program_calls_itself, "export_direct");

/// Every fixture has a row and every row a fixture.
#[test]
fn every_site_has_a_row() {
    let mut have: Vec<String> = std::fs::read_dir(fixture("net_read").parent().unwrap())
        .unwrap()
        .map(|e| {
            e.unwrap()
                .path()
                .file_stem()
                .unwrap()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    have.sort();
    let mut rows: Vec<String> = ROWS.iter().map(|(n, _, _)| n.to_string()).collect();
    rows.sort();
    assert_eq!(have, rows);
}
