//! wolf-lang#1487: a build that runs N compiles at once says so with
//! `WOLF_JOBS=N`, and each compile then sizes its worker pool to its share of
//! the CPUs instead of taking all of them. Unset, or 1, the pool is what it
//! always was; `RAYON_NUM_THREADS` still wins; a malformed value is refused.
//! `--verbose` names the pool in one line, and a build without it prints
//! nothing new.
mod lane_exit;

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn wolf() -> &'static str {
    lane_exit::wolf()
}
/// The CPU count `wolf` sees on this host (the same call it makes).
fn cpus() -> usize {
    std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1)
}
fn plural(n: usize, word: &str) -> String {
    if n == 1 {
        format!("1 {word}")
    } else {
        format!("{n} {word}s")
    }
}
fn fixture(name: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("pool-size-{name}"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("main.lu"), "fn main() -> !int { 0 }\n").unwrap();
    dir
}
/// `wolf build --emit=wir` with every pool variable removed; a row sets what
/// it tests.
fn build(name: &str) -> Command {
    let dir = fixture(name);
    let mut c = Command::new(wolf());
    c.env_remove("WOLF_STD")
        .env_remove("WOLF_STATUS_AFTER")
        .env_remove("WOLF_JOBS")
        .env_remove("RAYON_NUM_THREADS")
        .env_remove("RAYON_RS_NUM_CPUS")
        .arg("build")
        .arg(dir.join("main.lu"))
        .arg("--emit=wir")
        .arg("-o")
        .arg(dir.join("main.wir"));
    c
}
fn success(out: Output) -> Output {
    assert!(
        out.status.success(),
        "{:?}\n{}",
        out.status,
        String::from_utf8_lossy(&out.stderr)
    );
    out
}
/// The one `wolf build: worker pool of ...` line of a `--verbose` build.
fn pool_line(mut c: Command) -> String {
    let out = success(c.arg("--verbose").output().unwrap());
    let err = String::from_utf8_lossy(&out.stderr).into_owned();
    let lines: Vec<&str> = err
        .lines()
        .filter(|l| l.starts_with("wolf build: worker pool"))
        .collect();
    assert_eq!(lines.len(), 1, "one worker pool line in:\n{err}");
    lines[0].to_string()
}

#[test]
fn no_signal_keeps_every_cpu() {
    let c = cpus();
    assert_eq!(
        pool_line(build("none")),
        format!(
            "wolf build: worker pool of {} (this machine's {})",
            plural(c, "thread"),
            plural(c, "CPU")
        )
    );
}

#[test]
fn wolf_jobs_divides_the_cpus() {
    let c = cpus();
    let mut b = build("two");
    b.env("WOLF_JOBS", "2");
    assert_eq!(
        pool_line(b),
        format!(
            "wolf build: worker pool of {} (WOLF_JOBS=2 on {})",
            plural((c / 2).max(1), "thread"),
            plural(c, "CPU")
        )
    );
}

#[test]
fn wolf_jobs_above_the_cpus_gives_one_thread() {
    let c = cpus();
    let jobs = c * 4;
    let mut b = build("many");
    b.env("WOLF_JOBS", jobs.to_string());
    assert_eq!(
        pool_line(b),
        format!(
            "wolf build: worker pool of 1 thread (WOLF_JOBS={jobs} on {})",
            plural(c, "CPU")
        )
    );
}

#[test]
fn wolf_jobs_one_keeps_every_cpu() {
    let c = cpus();
    let mut b = build("one");
    b.env("WOLF_JOBS", "1");
    assert_eq!(
        pool_line(b),
        format!(
            "wolf build: worker pool of {} (WOLF_JOBS=1 on {})",
            plural(c, "thread"),
            plural(c, "CPU")
        )
    );
}

#[test]
fn rayon_num_threads_still_wins() {
    let mut b = build("rayon");
    b.env("RAYON_NUM_THREADS", "3").env("WOLF_JOBS", "2");
    assert_eq!(
        pool_line(b),
        "wolf build: worker pool of 3 threads (RAYON_NUM_THREADS=3)"
    );
}

#[test]
fn malformed_wolf_jobs_is_refused() {
    for (i, value) in ["0", "-1", "x", "", "2.5", " 4"].iter().enumerate() {
        let mut b = build(&format!("bad{i}"));
        b.env("WOLF_JOBS", value);
        let out = b.output().unwrap();
        let err = String::from_utf8_lossy(&out.stderr);
        assert_eq!(
            out.status.code(),
            Some(2),
            "WOLF_JOBS=`{value}` must be refused with exit 2:\n{err}"
        );
        assert!(
            err.contains("WOLF_JOBS") && err.contains(&format!("`{value}`")),
            "the refusal names the variable and the value `{value}`:\n{err}"
        );
    }
}

#[test]
fn a_plain_build_prints_nothing_new() {
    let mut b = build("plain");
    b.env("WOLF_JOBS", "2");
    let out = success(b.output().unwrap());
    assert_eq!(out.stdout, b"");
    assert_eq!(
        out.stderr, b"",
        "without --verbose, WOLF_JOBS adds nothing to stderr"
    );
}
