//! wolf-lang#1255: name resolution stays linear in the program it resolves.
//!
//! The binder-variant analysis once walked the whole module for every name a
//! `let`, `var`, `for`, `else |…|` or `select` receive binds: it copied and
//! sorted the module's items and re-walked each file to every item. One file
//! of N enums and N functions then cost N³ to resolve. This row resolves a
//! generated program at N and 2N pairs (`conform-run --phase=resolve`) and
//! bounds the ratio of the two children's own CPU time, user plus system,
//! read from `wait4`.
//!
//! A linear resolution costs at most 2x for a 2x program on any machine (a
//! fixed start-up cost only lowers the ratio), a quadratic one 4x, and the
//! walk about 7x in the test profile. The verdict is the median of seven
//! interleaved pairs' own ratios, after one warm-up pair, against 3.0. A slow
//! or busy host scales both children of a pair alike, so it cannot turn a
//! linear resolution red, and one disturbed child cannot move the median.
#![cfg(unix)]

mod lane_exit;

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// Pairs of the small program; the large one has twice as many.
const N: usize = 100;
/// Names each generated function binds with `let`.
const LETS: usize = 4;
/// Interleaved pairs the verdict reads.
const PAIRS: usize = 7;
/// The largest median ratio cost(2N) / cost(N) a linear resolution may show.
const BOUND: f64 = 3.0;
/// No child of this row may run longer, in wall seconds.
const CAP: Duration = Duration::from_secs(120);

/// One file of `n` enums and `n` functions, interleaved. Each function binds
/// `LETS` lowercase names, none of which spells a variant, so no diagnostic
/// is due at any size.
fn program(n: usize) -> String {
    let mut s = String::new();
    for i in 0..n {
        s.push_str(&format!("enum E{i} {{ A{i}, B{i}, C{i} }}\n\n"));
        s.push_str(&format!(
            "fn step_{i}(x: int) -> int {{\n    let v0 = x + {i}\n"
        ));
        for j in 1..LETS {
            s.push_str(&format!("    let v{j} = v{} + 1\n", j - 1));
        }
        s.push_str(&format!("    v{}\n}}\n\n", LETS - 1));
    }
    let calls: Vec<String> = (0..n.min(4)).map(|i| format!("step_{i}(0)")).collect();
    s.push_str(&format!(
        "fn main() -> !int {{\n    let t = {}\n    t - t\n}}\n",
        calls.join(" + ")
    ));
    s
}

/// The program at `n` pairs, alone in its own directory (a directory is one
/// module).
fn fixture(n: usize) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("resolve_cost_lanes")
        .join(format!("n{n}"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create the fixture directory");
    std::fs::write(dir.join("main.lu"), program(n)).expect("write main.lu");
    dir
}

fn seconds(t: libc::timeval) -> f64 {
    t.tv_sec as f64 + t.tv_usec as f64 / 1e6
}

/// Resolve the program in `dir` once: the child's own CPU seconds. The record
/// must say the run reached `resolve` and passed; anything else is a failure
/// of the setup, reported as such, never a cost.
fn resolve_cpu(dir: &Path) -> f64 {
    let stderr_path = dir.join("stderr.txt");
    let stderr = std::fs::File::create(&stderr_path).expect("create stderr file");
    let mut child = Command::new(lane_exit::wolf())
        .args([
            "conform-run",
            "--deny-warnings",
            "--json",
            "--phase=resolve",
            "main.lu",
        ])
        .current_dir(dir)
        .env_remove("WOLF_STD")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(stderr)
        .spawn()
        .expect("spawn wolf conform-run");
    let pid = child.id() as libc::pid_t;
    let start = Instant::now();
    // wait4 reaps the child with its rusage, which std's wait does not
    // return. The record is a few hundred bytes, far below a pipe's buffer, so
    // the child never blocks on stdout before it exits.
    let (status, usage) = loop {
        let mut status = 0;
        // SAFETY: an all-zero rusage is a valid value of that plain C struct.
        let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
        // SAFETY: status and usage are live out-parameters, and pid names this
        // function's own child, which nothing else reaps.
        let got = unsafe { libc::wait4(pid, &mut status, libc::WNOHANG, &mut usage) };
        assert!(
            got == 0 || got == pid,
            "wait4: {}",
            std::io::Error::last_os_error()
        );
        if got == pid {
            break (status, usage);
        }
        if start.elapsed() > CAP {
            child.kill().expect("kill only the timed-out child");
            let _ = child.wait();
            panic!(
                "resolving {} took more than {} s",
                dir.display(),
                CAP.as_secs()
            );
        }
        std::thread::sleep(Duration::from_millis(1));
    };
    let mut record = String::new();
    child
        .stdout
        .take()
        .expect("piped stdout")
        .read_to_string(&mut record)
        .expect("read the record");
    // wait4 already reaped the pid, so std's Child owns nothing live.
    drop(child);
    let err = std::fs::read_to_string(&stderr_path).unwrap_or_default();
    assert!(
        libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0,
        "{}: wait status {status:#x}: {err}",
        dir.display()
    );
    let rec: serde_json::Value = serde_json::from_str(&record)
        .unwrap_or_else(|e| panic!("{}: the record parses ({e}): {record}", dir.display()));
    assert_eq!(
        (rec["phase_reached"].as_str(), rec["verdict"].as_str()),
        (Some("resolve"), Some("pass")),
        "{}: {record}{err}",
        dir.display()
    );
    seconds(usage.ru_utime) + seconds(usage.ru_stime)
}

#[test]
fn resolution_cost_grows_linearly_with_the_program() {
    let small = fixture(N);
    let large = fixture(2 * N);
    // One warm-up pair, discarded: it pays for the first load of the binary.
    resolve_cpu(&small);
    resolve_cpu(&large);
    let mut pairs = Vec::with_capacity(PAIRS);
    for k in 0..PAIRS {
        // The order alternates, so a host that drifts during the row charges
        // the small child first as often as the large one.
        let (s, l) = if k % 2 == 0 {
            let s = resolve_cpu(&small);
            (s, resolve_cpu(&large))
        } else {
            let l = resolve_cpu(&large);
            (resolve_cpu(&small), l)
        };
        assert!(s > 0.0, "the small child reported no CPU time");
        pairs.push((s, l, l / s));
    }
    let mut ratios: Vec<f64> = pairs.iter().map(|p| p.2).collect();
    ratios.sort_by(f64::total_cmp);
    let median = ratios[PAIRS / 2];
    let shown: Vec<String> = pairs
        .iter()
        .map(|(s, l, r)| format!("{s:.3}/{l:.3}={r:.2}"))
        .collect();
    eprintln!(
        "REPORT resolve-cost N={N} 2N={} median-ratio={median:.2} bound={BOUND} pairs: {}",
        2 * N,
        shown.join(" ")
    );
    assert!(
        median <= BOUND,
        "resolving {} pairs costs {median:.2}x the CPU of {N} (bound {BOUND}): \
         resolution grows faster than the program; pairs small/large=ratio: {}",
        2 * N,
        shown.join(" ")
    );
}
