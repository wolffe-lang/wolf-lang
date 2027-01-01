//! wolf-lang#1399 (`[os.fs.error]`) — `fs_close` answers the host's close.
//!
//! Some write errors arrive only at `close(2)`: a network file system's
//! delayed write-back failure, `EIO` or `ENOSPC`. Until wolf-lang#1399 every
//! machine closed a handle by dropping its file, which throws the host's
//! answer away, so such a close answered success. A shim
//! (`fixtures/fs_close/closefail.c`, `LD_PRELOAD` on linux, dyld's
//! interposing on macOS) makes the first close of `closefail.dat` and then
//! answers it `EIO`; `close_rows.lu` prints what each close answered.
//!
//! `fs_write_text` and `fs_write_bytes` close a file of their own, and threw
//! the answer away in the same way: `write_close_rows.lu` and
//! `write_short_rows.lu`. The close is real and the refusal is the shim's: no
//! file system here refuses one.
//!
//! The rows run on the checked machine (the `wolf` process under
//! `conform-run`, whose own close the shim refuses) and as native and
//! release binaries, each once without the shim (every close `ok`) and
//! once with it. lupin is a separate implementation with a close of its
//! own, and is not run here. Nothing here is signalled or faulted.

#![cfg(unix)]

mod lane_exit;

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

fn wolf() -> &'static str {
    lane_exit::wolf()
}

/// A `REPORT` line for the CI log even when the test passes.
fn report(line: &str) {
    use std::io::Write as _;
    let mut err = std::io::stderr().lock();
    let _ = writeln!(err, "{line}");
    let _ = err.flush();
}

fn fixture(name: &str) -> PathBuf {
    let p = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/fs_close")
        .join(name);
    assert!(p.is_file(), "fixture missing: {}", p.display());
    p
}

fn scratch(test: &str) -> PathBuf {
    let d = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join("fs_close_lanes")
        .join(test);
    if d.exists() {
        std::fs::remove_dir_all(&d).expect("old scratch removed");
    }
    std::fs::create_dir_all(&d).expect("scratch dir");
    d
}

fn run_in(mut cmd: Command, dir: &Path) -> Output {
    cmd.current_dir(dir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    cmd.output().expect("spawn")
}

fn build(entry: &Path, dir: &Path, release: bool) -> Option<PathBuf> {
    let tier = if release { "release" } else { "native" };
    let exe = dir.join(format!("close_rows-{tier}{}", std::env::consts::EXE_SUFFIX));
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

/// The close shim built for this host. No C compiler is a loud skip, and a
/// failure on CI's runners (`GITHUB_ACTIONS`), which carry one.
fn build_shim(dir: &Path) -> Option<(PathBuf, &'static str)> {
    let src = fixture("closefail.c");
    let (out, var) = if cfg!(target_os = "macos") {
        (dir.join("closefail.dylib"), "DYLD_INSERT_LIBRARIES")
    } else {
        (dir.join("closefail.so"), "LD_PRELOAD")
    };
    let mut cc = Command::new("cc");
    if cfg!(target_os = "macos") {
        cc.arg("-dynamiclib");
    } else {
        cc.args(["-shared", "-fPIC"]);
    }
    cc.args(["-O1", "-Wall", "-o"]).arg(&out).arg(&src);
    if cfg!(target_os = "linux") {
        cc.arg("-ldl");
    }
    match cc.output() {
        Ok(o) if o.status.success() => Some((out, var)),
        other => {
            let why = match other {
                Ok(o) => String::from_utf8_lossy(&o.stderr).into_owned(),
                Err(e) => e.to_string(),
            };
            assert!(
                std::env::var("GITHUB_ACTIONS").as_deref() != Ok("true"),
                "CI's runner carries a C compiler and the close shim did not build: {why}"
            );
            lane_exit::absent(
                lane_exit::Scope::Whole,
                "cc",
                &format!("no C compiler built the close shim ({why}); the rows did not run"),
            );
            None
        }
    }
}

/// The program's standard output on one machine: the checked machine's
/// from its `conform-run --json` record (which must say `exit(0)`), a
/// binary's from the process (which must exit 0).
fn stdout_of(machine: &str, out: &Output) -> String {
    let stderr = String::from_utf8_lossy(&out.stderr);
    if machine == "checked" {
        let text = String::from_utf8_lossy(&out.stdout).replace('\r', "");
        let rec: serde_json::Value = text
            .lines()
            .rev()
            .find_map(|l| {
                l.find('{')
                    .and_then(|i| serde_json::from_str(l[i..].trim()).ok())
            })
            .unwrap_or_else(|| panic!("the checked machine's record parses: {text}\n{stderr}"));
        assert_eq!(
            rec["verdict"], "exit(0)",
            "the checked machine's verdict: {rec}\n{stderr}"
        );
        rec["stdout_inline"].as_str().unwrap_or("").to_string()
    } else {
        assert_eq!(
            out.status.code(),
            Some(0),
            "the {machine} run: {stderr}\n{}",
            String::from_utf8_lossy(&out.stdout)
        );
        String::from_utf8_lossy(&out.stdout).replace('\r', "")
    }
}

/// What every machine prints with the shim loaded: the refused close is
/// `io` with `EIO` (5 on linux and macOS) beside it.
const REFUSED: &str = "failing close: io errno=5\n\
                       second close: io errno=0\n\
                       plain close: ok errno=0\n\
                       std close: io errno=0\n\
                       kept: abc\n";

/// What every machine prints without it.
const CLEAN: &str = "failing close: ok errno=0\n\
                     second close: io errno=0\n\
                     plain close: ok errno=0\n\
                     std close: io errno=0\n\
                     kept: abc\n";

/// Files past [`LIMIT`] are refused with `EFBIG`, in the child only: the
/// signal that would end it instead is ignored.
fn limit_files(cmd: &mut Command) {
    use std::os::unix::process::CommandExt as _;
    // SAFETY: setrlimit and signal are async-signal-safe, and nothing else
    // runs between the fork and the exec.
    unsafe {
        cmd.pre_exec(|| {
            let limit = libc::rlimit {
                rlim_cur: LIMIT as libc::rlim_t,
                rlim_max: LIMIT as libc::rlim_t,
            };
            if libc::setrlimit(libc::RLIMIT_FSIZE, &limit) != 0
                || libc::signal(libc::SIGXFSZ, libc::SIG_IGN) == libc::SIG_ERR
            {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

/// The largest file a limited run may write.
const LIMIT: u64 = 16 * 1024;

/// What one run printed: the machine, whether the shim was loaded, the
/// closes it refused, the output.
type Run = (String, bool, usize, String);

/// `program` on the checked machine, native and release, each without the
/// shim and with it refusing the first `times` closes. `limited` runs may
/// write no file past [`LIMIT`]. Empty where no C compiler builds the shim.
fn every_run(test: &str, program: &str, times: usize, limited: bool) -> Vec<Run> {
    let dir = scratch(test);
    let Some((shim, var)) = build_shim(&dir) else {
        return Vec::new();
    };
    let entry = fixture(program);
    let mut machines: Vec<(String, Vec<String>)> = vec![(
        "checked".into(),
        vec![
            wolf().into(),
            "conform-run".into(),
            entry.to_string_lossy().into_owned(),
            "--checked".into(),
            "--json".into(),
        ],
    )];
    for release in [false, true] {
        if let Some(exe) = build(&entry, &dir, release) {
            let tier = if release { "release" } else { "native" };
            machines.push((tier.into(), vec![exe.to_string_lossy().into_owned()]));
        }
    }
    let work = dir.join("w");
    let log = dir.join("refused.log");
    let mut seen = Vec::new();
    for (machine, argv) in &machines {
        for shimmed in [false, true] {
            let _ = std::fs::remove_dir_all(&work);
            std::fs::create_dir_all(&work).expect("the rows' directory");
            let _ = std::fs::remove_file(&log);
            let mut cmd = Command::new(&argv[0]);
            cmd.args(&argv[1..])
                .env_remove("LD_PRELOAD")
                .env_remove("DYLD_INSERT_LIBRARIES")
                .env("CLOSEFAIL_LOG", &log)
                .env("CLOSEFAIL_TIMES", times.to_string());
            if limited {
                limit_files(&mut cmd);
            }
            if shimmed {
                cmd.env(var, &shim);
            }
            let out = run_in(cmd, &work);
            let got = stdout_of(machine, &out);
            let refusals = std::fs::read_to_string(&log)
                .unwrap_or_default()
                .lines()
                .filter(|l| l.starts_with("refused ") && l.ends_with("closefail.dat"))
                .count();
            report(&format!(
                "REPORT {program} {machine} shim={shimmed}: refusals={refusals} {got:?}"
            ));
            seen.push((machine.clone(), shimmed, refusals, got));
        }
    }
    seen
}

/// Every run refused `times` closes with the shim and none without it, and
/// printed `refused` or `clean`.
fn judge(seen: &[Run], times: usize, refused: &str, clean: &str) {
    for (machine, shimmed, refusals, got) in seen {
        let (want, want_refusals) = if *shimmed {
            (refused, times)
        } else {
            (clean, 0)
        };
        assert_eq!(
            *refusals, want_refusals,
            "the shim's refusals on the {machine} machine (shim={shimmed})"
        );
        assert_eq!(
            got, want,
            "the {machine} machine's closes (shim={shimmed}); every run: {seen:?}"
        );
    }
}

/// wolf-lang#1399: a close the host refuses is `io` with the host's number
/// in `os_error()` on the checked machine, native and release; the handle
/// leaves the table anyway (a second close is `io` with no number), a
/// close the host accepts is `ok`, and a standard stream is never closed.
/// The shim refuses exactly one close per run, so the red before the fix is
/// the machine throwing the host's answer away, never a close not made.
#[test]
fn a_close_the_host_refuses_is_io_on_every_machine() {
    judge(
        &every_run("refused", "close_rows.lu", 1, false),
        1,
        REFUSED,
        CLEAN,
    );
}

/// A whole-file write whose close the host refuses is `io` with the host's
/// number, for `fs_write_text` and `fs_write_bytes` alike, and leaves no
/// descriptor open. A refused open keeps its own number.
#[test]
fn a_write_refused_at_the_close_is_io_on_every_machine() {
    let rest = "left open: 0\none held: 1\nplain: ok errno=0\n\
                directory: io errno=21\nkept: abc defg\n";
    judge(
        &every_run("write_refused", "write_close_rows.lu", 2, false),
        2,
        &format!("text: io errno=5\nbytes: io errno=5\n{rest}"),
        &format!("text: ok errno=0\nbytes: ok errno=0\n{rest}"),
    );
}

/// The earlier refusal wins: a write stopped part way answers `EFBIG` (27
/// on linux and macOS) whether or not the close is refused after it.
#[test]
fn a_short_write_keeps_its_answer_when_the_close_is_refused_too() {
    let want = "text: io errno=27\nbytes: io errno=27\nwritten: 16384 16384\n";
    judge(
        &every_run("write_short", "write_short_rows.lu", 2, true),
        2,
        want,
        want,
    );
}
