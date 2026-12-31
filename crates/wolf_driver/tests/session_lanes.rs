//! s290 (`[os.proc.session]`, `[os.term.session]`) — a child started in
//! a new session, and this process into a session of its own, on the
//! checked machine (`conform-run --json --checked`) and as native and
//! release binaries, linux also under `taskset` on four CPUs.
//!
//! Every live row runs on a pseudo-terminal this test opens, so the
//! program has a controlling terminal to leave: the test's child leads a
//! new session there and takes the terminal (`setsid`, `TIOCSCTTY`), as a
//! login shell is started. Nothing here signals a process, and nothing
//! moves any process but the test's own children, so the rows run on the
//! host itself: a linux gauntlet's container, CI's macOS runner.
//!
//! - `a_spawned_child_leads_a_new_session` (`fixtures/session/spawn.lu`,
//!   its child `child.lu` built natively): the child's session, group and
//!   process ids are one number, `/dev/tty` fails with 6 in it, the map
//!   (its stdout onto a pipe) and the defaults (`QUIT` set back) are
//!   placed, and the parent's session and terminal are unchanged.
//! - `this_process_into_a_session_of_its_own` (`mover.lu`): as the
//!   session's leader the call is `denied` with 1 and nothing moves; as a
//!   child of the leader's shell it moves, and after it `/dev/tty` fails
//!   with 6, a second call is `denied` and the old terminal's foreground
//!   is `io`.
//! - `a_forked_child_moves_from_a_task_and_its_restore_restores`
//!   (`forked.lu`, native and release: the checked machine has no fork).
//! - `lupin_does_not_resolve_the_session_calls_before_its_mirror`: the
//!   corpus rows on a sibling lupin, pinned by version.
//! - `another_process_s_session` (`sid_of.lu`, `[os.term.session.of]`,
//!   wolf-lang#1677): a child in a session of its own, one in this
//!   program's, one ended and not waited for, one waited for.
//! - `a_session_led_from_outside_the_namespace_is_unsupported`
//!   (`sid_of_namespace.lu`, linux): the host answers 0. A host that lets no
//!   unprivileged process make a namespace says so in a NOTE, and
//!   `wolf_rt`'s and the checked machine's own tests hold the 0.
//!
//! At the base every fixture is E0301 at `wolf build` (exit 2): a red,
//! never a skip.

mod lane_exit;

use std::path::{Path, PathBuf};
use std::process::Command;

mod test_cpus;

fn wolf() -> &'static str {
    lane_exit::wolf()
}

fn workspace() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("the workspace")
        .to_path_buf()
}

/// The lupin releases that predate wolf-interp's mirror of s290: each
/// answers a program naming the three calls "does not resolve".
const PRE_MIRROR_LUPIN: &[&str] = &["0.1.60"];

/// lupin's record: verdict, by-name reason, version.
fn record_fields(text: &str) -> (String, String, String) {
    text.lines()
        .rev()
        .find_map(|l| {
            l.find('{').and_then(|i| {
                serde_json::from_str::<serde_json::Value>(l[i..].trim())
                    .ok()
                    .map(|v| {
                        let s = |k: &str| v[k].as_str().unwrap_or("").to_string();
                        (s("verdict"), s("x-unsupported"), s("impl_version"))
                    })
            })
        })
        .unwrap_or_default()
}

#[test]
fn lupin_does_not_resolve_the_session_calls_before_its_mirror() {
    let Some(lupin) = lane_exit::lupin(lane_exit::Scope::Whole) else {
        return;
    };
    let entry = workspace().join("corpus/os/session_rows.lu");
    let out = Command::new(&lupin)
        .arg("conform-run")
        .arg(&entry)
        .arg("--json")
        .output()
        .expect("lupin runs");
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    let (verdict, reason, version) = record_fields(&text);
    eprintln!("s290 lupin {version}: {verdict} ({reason})");
    if PRE_MIRROR_LUPIN.contains(&version.as_str()) {
        assert_eq!(verdict, "unsupported", "lupin {version}: {text}");
        assert!(
            reason.contains("does not resolve"),
            "lupin {version} predates the mirror: {reason}"
        );
    } else if cfg!(windows) {
        // windows has no such sessions: past the shape rows every machine
        // answers `unsupported`, and lupin prints the row's own header.
        let row = std::fs::read_to_string(&entry).expect("the row reads");
        let want = row
            .split_once("stdout=\"")
            .and_then(|(_, rest)| rest.split_once("\")"))
            .expect("the row declares its stdout")
            .0
            .replace("\\n", "\n");
        let rec: serde_json::Value = text
            .lines()
            .rev()
            .find_map(|l| serde_json::from_str(l.trim()).ok())
            .expect("lupin's record parses");
        assert_eq!(verdict, "exit(0)", "lupin {version}: {text}");
        assert_eq!(
            rec["stdout_inline"].as_str().unwrap_or("").trim_end(),
            want,
            "lupin {version} on windows"
        );
    } else {
        // The mirror: the shape rows are its own, and the first call past
        // its shape (the forged source's) is refused by name.
        assert_eq!(verdict, "unsupported", "lupin {version}: {text}");
        assert!(
            reason.contains("os_spawn_session"),
            "lupin {version} refuses the spawn by name: {reason}"
        );
    }
}

/// The lupin releases that predate wolf-interp's mirror of `os_sid_of`.
const PRE_SID_OF_LUPIN: &[&str] = &["0.1.60", "0.1.61", "0.1.62", "0.1.63", "0.1.64"];

#[test]
fn lupin_does_not_resolve_os_sid_of_before_its_mirror() {
    let Some(lupin) = lane_exit::lupin(lane_exit::Scope::Whole) else {
        return;
    };
    let out = Command::new(&lupin)
        .arg("conform-run")
        .arg(workspace().join("corpus/os/session_of_rows.lu"))
        .arg("--json")
        .output()
        .expect("lupin runs");
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    let (verdict, reason, version) = record_fields(&text);
    eprintln!("#1677 lupin {version}: {verdict} ({reason})");
    if PRE_SID_OF_LUPIN.contains(&version.as_str()) {
        assert_eq!(verdict, "unsupported", "lupin {version}: {text}");
        assert!(
            reason.contains("does not resolve"),
            "lupin {version} predates the mirror: {reason}"
        );
    }
}

#[cfg(unix)]
mod unix {
    use super::*;
    use std::os::unix::process::CommandExt as _;

    fn fixture(name: &str) -> PathBuf {
        let p = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/session")
            .join(name);
        assert!(p.is_file(), "fixture missing: {}", p.display());
        p
    }

    fn scratch(test: &str) -> PathBuf {
        let d = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
            .join("session_lanes")
            .join(test);
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).expect("scratch dir");
        d
    }

    /// `wolf build` of a fixture into `dir`; a refusal (E0301 at the base:
    /// exit 2) is a failure, never a skip.
    fn build(entry: &Path, dir: &Path, release: bool) -> PathBuf {
        let stem = entry.file_stem().unwrap().to_string_lossy().into_owned();
        let bin = dir.join(format!("{stem}{}", if release { "-release" } else { "" }));
        let mut cmd = Command::new(wolf());
        cmd.arg("build")
            .arg(entry)
            .arg("--no-cache")
            .arg("-o")
            .arg(&bin);
        if release {
            cmd.arg("--release");
        }
        let out = cmd.output().expect("wolf build runs");
        assert!(
            out.status.success(),
            "wolf build {} (release={release}) exit {:?}: {}",
            entry.display(),
            out.status.code(),
            String::from_utf8_lossy(&out.stderr)
        );
        bin
    }

    /// A machine: its name and the argv that runs a fixture on it (the
    /// fixture's path is the last word for the checked machine).
    struct Lane {
        name: String,
        argv: Vec<String>,
        checked: bool,
    }

    /// The checked machine, native, release, and native under `taskset`
    /// (linux) for `entry`.
    fn lanes(entry: &Path, dir: &Path, checked: bool) -> Vec<Lane> {
        let mut out = Vec::new();
        if checked {
            out.push(Lane {
                name: "checked".into(),
                argv: vec![
                    wolf().into(),
                    "conform-run".into(),
                    "--json".into(),
                    "--checked".into(),
                    entry.to_string_lossy().into_owned(),
                ],
                checked: true,
            });
        }
        for (tier, release) in [("native", false), ("release", true)] {
            let bin = build(entry, dir, release).to_string_lossy().into_owned();
            out.push(Lane {
                name: tier.into(),
                argv: vec![bin.clone()],
                checked: false,
            });
            if release {
                continue;
            }
            if let Some(pin) = test_cpus::pin(4, module_path!()) {
                let mut argv = pin.argv();
                argv.push(bin);
                out.push(Lane {
                    name: format!("{tier} {}", pin.label()),
                    argv,
                    checked: false,
                });
            }
        }
        out
    }

    /// Run `argv` in `dir` on a fresh pseudo-terminal, as the leader of a
    /// new session whose controlling terminal it is, and read the
    /// terminal until the last holder of its slave is gone.
    fn pty_run(argv: &[String], dir: &Path) -> (std::process::ExitStatus, String) {
        use std::io::Read as _;
        use std::os::fd::FromRawFd as _;
        use std::os::unix::fs::OpenOptionsExt as _;
        use std::process::Stdio;
        // SAFETY: pty calls on descriptors this test owns; the child's hook
        // makes only async-signal-safe calls.
        unsafe {
            let m = libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY);
            assert!(m >= 0, "posix_openpt");
            assert_eq!(libc::grantpt(m), 0, "grantpt");
            assert_eq!(libc::unlockpt(m), 0, "unlockpt");
            let name = std::ffi::CStr::from_ptr(libc::ptsname(m))
                .to_string_lossy()
                .into_owned();
            let mut master = std::fs::File::from_raw_fd(m);
            let slave = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .custom_flags(libc::O_NOCTTY)
                .open(&name)
                .expect("open the pty's slave");
            let reader = std::thread::spawn(move || {
                let mut text = Vec::new();
                let mut b = [0u8; 4096];
                loop {
                    match master.read(&mut b) {
                        Ok(0) | Err(_) => return text,
                        Ok(n) => text.extend_from_slice(&b[..n]),
                    }
                }
            });
            let mut cmd = Command::new(&argv[0]);
            cmd.args(&argv[1..])
                .current_dir(dir)
                .stdin(Stdio::from(slave.try_clone().expect("dup")))
                .stdout(Stdio::from(slave.try_clone().expect("dup")))
                .stderr(Stdio::from(slave));
            cmd.pre_exec(|| {
                if libc::setsid() < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                if libc::ioctl(0, libc::TIOCSCTTY as _, 0) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
            let status = cmd.status().expect("run under the pty");
            // The last slave copy goes with the command; the master then
            // reads the end of the transcript.
            drop(cmd);
            let text = reader.join().expect("pty reader");
            (status, String::from_utf8_lossy(&text).replace('\r', ""))
        }
    }

    /// What the program printed: the checked machine's record's
    /// `stdout_inline` (its `print` stream is a buffer), a binary's
    /// terminal transcript otherwise.
    fn printed(lane: &Lane, transcript: &str) -> String {
        if !lane.checked {
            return transcript.to_string();
        }
        let start = transcript
            .find("{\"")
            .unwrap_or_else(|| panic!("{}: no record on the terminal:\n{transcript}", lane.name));
        let record = serde_json::Deserializer::from_str(&transcript[start..])
            .into_iter::<serde_json::Value>()
            .next()
            .and_then(Result::ok)
            .unwrap_or_else(|| panic!("{}: an unreadable record:\n{transcript}", lane.name));
        record["stdout_inline"].as_str().unwrap_or("").to_string()
    }

    fn expect_lines(lane: &Lane, got: &str, want: &[&str], transcript: &str) {
        for w in want {
            assert!(
                got.lines().any(|l| l == *w),
                "{}: missing line {w:?}\n--- printed\n{got}\n--- terminal\n{transcript}",
                lane.name
            );
        }
    }

    #[test]
    fn a_spawned_child_leads_a_new_session() {
        let dir = scratch("spawn");
        let child = build(&fixture("child.lu"), &dir, false);
        std::fs::write(dir.join("s290.child"), child.to_string_lossy().as_bytes())
            .expect("name the child");
        for lane in lanes(&fixture("spawn.lu"), &dir, true) {
            let mut argv = lane.argv.clone();
            if !lane.checked {
                argv.push(child.to_string_lossy().into_owned());
            }
            let (status, transcript) = pty_run(&argv, &dir);
            let got = printed(&lane, &transcript);
            eprintln!("s290 {} spawn: {status:?}\n{got}", lane.name);
            expect_lines(
                &lane,
                &got,
                &[
                    "parent: leads its session true",
                    "child: sid=pid true, pgid=pid true, tty 6, quit ignored false",
                    "parent: defaults 4, child status 0, child is another process true",
                    "child: sid=pid true, pgid=pid true, tty 6, quit ignored true",
                    "parent: defaults 0, child status 0, child is another process true",
                    "parent: session unchanged true",
                    "parent: /dev/tty opens true",
                ],
                &transcript,
            );
            assert!(status.success(), "{}: {status:?}\n{transcript}", lane.name);
        }
    }

    #[test]
    fn this_process_into_a_session_of_its_own() {
        let dir = scratch("mover");
        for lane in lanes(&fixture("mover.lu"), &dir, true) {
            // As the session's leader: refused, nothing moves.
            let (status, transcript) = pty_run(&lane.argv, &dir);
            let got = printed(&lane, &transcript);
            eprintln!("s290 {} mover as the leader: {status:?}\n{got}", lane.name);
            expect_lines(
                &lane,
                &got,
                &[
                    "mover: a terminal before true, leads its session true",
                    "mover: setsid denied, error 1",
                    "mover: sid=pid true, pgid=pid true",
                    "mover: a terminal after true, error 0",
                    "mover: again denied, error 1",
                    "mover: the old terminal's foreground ok",
                ],
                &transcript,
            );
            assert!(status.success(), "{}: {status:?}\n{transcript}", lane.name);
            // As a child of the leader's shell, in the leader's group: it
            // moves. `; :` keeps the shell from running the program in
            // its own place.
            let mut argv = vec![
                "/bin/sh".to_string(),
                "-c".to_string(),
                "\"$@\"; :".to_string(),
                "sh".to_string(),
            ];
            argv.extend(lane.argv.iter().cloned());
            let (status, transcript) = pty_run(&argv, &dir);
            let got = printed(&lane, &transcript);
            eprintln!(
                "s290 {} mover in the leader's group: {status:?}\n{got}",
                lane.name
            );
            expect_lines(
                &lane,
                &got,
                &[
                    "mover: a terminal before true, leads its session false",
                    "mover: setsid ok, error 0",
                    "mover: sid=pid true, pgid=pid true",
                    "mover: a terminal after false, error 6",
                    "mover: again denied, error 1",
                    "mover: the old terminal's foreground io",
                ],
                &transcript,
            );
            assert!(status.success(), "{}: {status:?}\n{transcript}", lane.name);
        }
    }

    #[test]
    fn a_forked_child_moves_from_a_task_and_its_restore_restores() {
        let dir = scratch("forked");
        for lane in lanes(&fixture("forked.lu"), &dir, false) {
            let (status, transcript) = pty_run(&lane.argv, &dir);
            eprintln!("s290 {} forked: {status:?}\n{transcript}", lane.name);
            expect_lines(
                &lane,
                &transcript,
                &[
                    "forked: setsid from a task ok, main reads sid=pid true",
                    "RESTORED",
                    "parent: child status 0, mode back true",
                ],
                &transcript,
            );
            assert!(status.success(), "{}: {status:?}\n{transcript}", lane.name);
        }
    }

    /// Run `argv` in `dir` and hold it to `want`, line for line.
    fn plain_run(lane: &Lane, argv: &[String], dir: &Path, want: &[&str]) {
        let out = Command::new(&argv[0])
            .args(&argv[1..])
            .current_dir(dir)
            .output()
            .expect("the lane runs");
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        let err = String::from_utf8_lossy(&out.stderr).into_owned();
        let got = printed(lane, &text);
        eprintln!("#1677 {}: {:?}\n{got}", lane.name, out.status);
        assert_eq!(
            got.lines().collect::<Vec<_>>(),
            want,
            "{}: {:?}\n--- stdout\n{text}\n--- stderr\n{err}",
            lane.name,
            out.status
        );
        assert!(out.status.success(), "{}: {err}", lane.name);
    }

    #[test]
    fn another_process_s_session() {
        let dir = scratch("sid_of");
        let ended = if cfg!(target_vendor = "apple") {
            "ended, not waited for: not_found 3"
        } else {
            "ended, not waited for: leads its session"
        };
        for lane in lanes(&fixture("sid_of.lu"), &dir, true) {
            plain_run(
                &lane,
                &lane.argv,
                &dir,
                &[
                    "in a session of its own: leads its session, another than ours true",
                    "in our session: true",
                    ended,
                    "waited for: not_found 3, status 0",
                ],
            );
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_session_led_from_outside_the_namespace_is_unsupported() {
        let enter = ["unshare", "--user", "--map-root-user", "--pid", "--fork"];
        let can = Command::new(enter[0])
            .args(&enter[1..])
            .arg("true")
            .output();
        if !can.as_ref().is_ok_and(|o| o.status.success()) {
            eprintln!("NOTE #1677: this host makes no process id namespace here: {can:?}");
            return;
        }
        let dir = scratch("sid_of_namespace");
        for lane in lanes(&fixture("sid_of_namespace.lu"), &dir, true) {
            let mut argv: Vec<String> = enter.iter().map(|s| (*s).to_string()).collect();
            argv.extend(lane.argv.iter().cloned());
            plain_run(
                &lane,
                &argv,
                &dir,
                &[
                    "outside: pid 1, os_sid 0, os_sid_of unsupported 0",
                    "inside: pid 1, os_sid 1, os_sid_of leads its session",
                ],
            );
        }
    }
}
