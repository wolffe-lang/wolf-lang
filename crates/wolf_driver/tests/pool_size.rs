//! wolf-lang#1487: a build that runs N compiles at once says so with
//! `WOLF_JOBS=N`, and each compile then sizes its worker pool to its share of
//! the CPUs instead of taking all of them. Unset, or 1, the pool is what it
//! always was; `RAYON_NUM_THREADS` still wins; a malformed value is refused.
//! `--verbose` names the pool in one line, and a build without it prints
//! nothing new. The threads a compile really has are counted from outside it,
//! on linux and macOS, so the line cannot be right while the pool is not.
mod lane_exit;
mod test_cpus;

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
/// `c` with every variable removed that sizes the pool or adds a thread.
fn no_pool_variable(c: &mut Command) -> &mut Command {
    c.env_remove("WOLF_STD")
        .env_remove("WOLF_STATUS_AFTER")
        .env_remove("WOLF_JOBS")
        .env_remove("RAYON_NUM_THREADS")
        .env_remove("RAYON_RS_NUM_CPUS")
}
/// `wolf build --emit=wir` with every pool variable removed; a row sets what
/// it tests.
fn build(name: &str) -> Command {
    let dir = fixture(name);
    let mut c = Command::new(wolf());
    no_pool_variable(&mut c)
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

/// rayon reads `RAYON_NUM_THREADS` first, and a 0 there asks for its default,
/// every CPU: the older `RAYON_RS_NUM_CPUS` is then not read. The line says
/// what the pool is, not what the older variable asked for.
#[test]
fn a_zero_rayon_num_threads_hides_the_older_variable() {
    let c = cpus();
    let mut b = build("zero");
    b.env("RAYON_NUM_THREADS", "0")
        .env("RAYON_RS_NUM_CPUS", (c + 1).to_string());
    assert_eq!(
        pool_line(b),
        format!(
            "wolf build: worker pool of {} (this machine's {})",
            plural(c, "thread"),
            plural(c, "CPU")
        )
    );
}

/// One past the largest count a 64-bit host can hold, and one far past it:
/// refused like any other malformed value, never wrapped or clamped.
#[test]
fn a_wolf_jobs_too_large_to_parse_is_refused() {
    let far = "9".repeat(60);
    for (i, value) in ["18446744073709551616", far.as_str()].iter().enumerate() {
        let mut b = build(&format!("large{i}"));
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

/// `RUST_MIN_STACK` (the stack of a std thread started without a size of its
/// own) at 2^47 bytes, more than a 47-bit user address space holds: the host
/// refuses the first worker thread. `wolf` says so in one line and exits 2; a
/// pool that did not start is never passed over. `-q` because the status
/// thread is refused too, with exit 2 and words of its own: without it a
/// compile that passed the pool over could still seem to refuse it.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn a_pool_that_cannot_start_is_refused() {
    let c = cpus();
    if c < 2 {
        eprintln!("SKIP: a_pool_that_cannot_start_is_refused: on one CPU WOLF_JOBS starts no pool");
        return;
    }
    let mut b = build("refused");
    b.arg("-q")
        .env("WOLF_JOBS", "2")
        .env("RUST_MIN_STACK", "140737488355328");
    let out = b.output().unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    let want = format!(
        "wolf: cannot start the worker pool of {} (WOLF_JOBS=2 on {}): ",
        plural(c / 2, "thread"),
        plural(c, "CPU")
    );
    assert_eq!(out.status.code(), Some(2), "a refusal exits 2:\n{err}");
    assert!(
        err.starts_with(&want) && err.len() > want.len() + 1 && err.lines().count() == 1,
        "one line, `{want}<the host's reason>`; got:\n{err}"
    );
}

/// The threads of a compile, counted from outside it.
///
/// `wolf build -q --emit=wir` writes its WIR into a FIFO this row opens and
/// does not drain. The text is several times what a pipe holds, so once its
/// first byte is here `wolf` waits in that write: resolve and type checking
/// are behind it, the pool exists, and a pool's threads last as long as the
/// process. `-q` starts no status thread, so what is left is the main thread
/// and the pool.
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod counted {
    use super::{Path, fixture, no_pool_variable, wolf};
    use crate::test_cpus::Pin;
    use std::io::{ErrorKind, Read};
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::OpenOptionsExt;
    use std::process::Command;
    use std::time::{Duration, Instant};

    const PATIENCE: Duration = Duration::from_secs(120);

    fn mkfifo(path: &Path) {
        let c = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
        // SAFETY: a valid C string and a mode; it only makes a directory entry.
        let made = unsafe { libc::mkfifo(c.as_ptr(), 0o600) };
        assert_eq!(made, 0, "mkfifo: {}", std::io::Error::last_os_error());
    }

    /// The live threads of `pid`, as the host lists them.
    fn threads_of(pid: u32) -> usize {
        if cfg!(target_os = "linux") {
            std::fs::read_dir(format!("/proc/{pid}/task"))
                .unwrap()
                .count()
        } else {
            // One line per thread under a heading.
            let out = Command::new("/bin/ps")
                .args(["-M", &pid.to_string()])
                .output()
                .unwrap();
            let lines = String::from_utf8_lossy(&out.stdout).lines().count();
            assert!(out.status.success() && lines > 1, "ps -M {pid}: {out:?}");
            lines - 1
        }
    }

    /// The pool's threads in a compile run with `vars`, under `pin`.
    pub fn pool(name: &str, vars: &[(&str, String)], pin: Option<&Pin>) -> usize {
        let dir = fixture(name);
        let mut text = String::new();
        for i in 0..1000 {
            text += &format!(
                "fn step_{i}(a: int) -> int {{\n    let b = a + {i}\n    \
                 if b > 7 {{ b * 2 }} else {{ b }}\n}}\n"
            );
        }
        text += "fn main() -> !int { 0 }\n";
        std::fs::write(dir.join("main.lu"), text).unwrap();
        let fifo = dir.join("main.wir");
        mkfifo(&fifo);
        // Non-blocking, so a `wolf` that ends early is seen, not waited for.
        let mut wir = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(&fifo)
            .unwrap();
        let mut c = match pin {
            Some(pin) => pin.command(wolf()),
            None => Command::new(wolf()),
        };
        let stderr = dir.join("stderr.txt");
        no_pool_variable(&mut c)
            .args(["build", "-q", "--emit=wir", "-o"])
            .arg(&fifo)
            .arg(dir.join("main.lu"))
            .stderr(std::fs::File::create(&stderr).unwrap());
        for (var, value) in vars {
            c.env(var, value);
        }
        let mut child = c.spawn().unwrap();
        let said = || std::fs::read_to_string(&stderr).unwrap_or_default();
        let start = Instant::now();
        let mut first = [0u8; 1];
        loop {
            match wir.read(&mut first) {
                Ok(1) => break,
                // No writer yet, or a writer with nothing written.
                Ok(_) => {}
                Err(e) if e.kind() == ErrorKind::WouldBlock => {}
                Err(e) => panic!("{name}: read the WIR: {e}"),
            }
            if let Some(status) = child.try_wait().unwrap() {
                panic!("{name}: wolf ended before its WIR: {status:?}\n{}", said());
            }
            if start.elapsed() > PATIENCE {
                let _ = child.kill();
                let _ = child.wait();
                panic!("{name}: no WIR after {PATIENCE:?}\n{}", said());
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        let threads = threads_of(child.id());
        let ended = child.try_wait().unwrap();
        assert!(ended.is_none(), "{name}: wolf ended while it was counted");
        let mut total = 1;
        let mut buf = vec![0u8; 1 << 16];
        loop {
            match wir.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => total += n,
                Err(e) if e.kind() == ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(1));
                }
                Err(e) => panic!("{name}: read the WIR: {e}"),
            }
        }
        let status = child.wait().unwrap();
        assert!(status.success(), "{name}: {status:?}\n{}", said());
        assert!(
            total > 128 * 1024,
            "{name}: {total} bytes of WIR may fit in a pipe, so wolf was not held"
        );
        threads - 1
    }
}

/// Every setting's pool, counted, on this host's CPUs and (linux) again on 4
/// and 16 of them, so the count is known and not only computed.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn the_process_has_the_threads_its_pool_was_given() {
    let mut wrong = Vec::new();
    let mut check = |cpus: usize, pin: Option<&test_cpus::Pin>| {
        let var = |name: &'static str, n: usize| (name, n.to_string());
        let cases = [
            (vec![], cpus),
            (vec![var("WOLF_JOBS", 1)], cpus),
            (vec![var("WOLF_JOBS", 4)], (cpus / 4).max(1)),
            (vec![var("WOLF_JOBS", 16)], (cpus / 16).max(1)),
            (
                vec![var("WOLF_JOBS", 16), var("RAYON_NUM_THREADS", cpus + 2)],
                cpus + 2,
            ),
            (
                vec![
                    var("RAYON_NUM_THREADS", 0),
                    var("RAYON_RS_NUM_CPUS", cpus + 1),
                ],
                cpus,
            ),
        ];
        for (i, (vars, want)) in cases.iter().enumerate() {
            let of = pin.map_or("host".to_string(), |p| format!("pin{}", p.n));
            let got = counted::pool(&format!("counted-{of}-{i}"), vars, pin);
            let line = format!("counted ({of}, {cpus} CPUs) {vars:?}: pool of {got}");
            println!("{line}");
            if got != *want {
                wrong.push(format!("{line}, not {want}"));
            }
        }
    };
    check(cpus(), None);
    for n in [4, 16] {
        if test_cpus::allocation().len() < n {
            println!("SKIP: fewer than {n} CPUs here: the pinned counts did not run");
            continue;
        }
        if let Some(pin) = test_cpus::pin(n, "the_process_has_the_threads_its_pool_was_given") {
            // A CPU quota can still hold the process below its pin.
            check(n.min(cpus()), Some(&pin));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}
