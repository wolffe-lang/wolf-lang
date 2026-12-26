//! A connection handed to a child, and a pair to hand one end of
//! (`[os.proc.adopt.stream]`, `[os.net.pair]`, `[os.proc.fds]`), on the
//! checked machine and as native and release programs, every one of them
//! the parent of every other.
//!
//! Before these calls a program could take a listener or a file its
//! parent left it, but a connection answered `io`; no spawn took a socket;
//! and nothing made a pair.
//!
//! Unix only: windows answers each call `unsupported`, by name, which the
//! corpus rows `net/pair_round_trip.lu`, `net/adopt_stream_rows.lu` and
//! `os/spawn_fds_socket_rows.lu` hold on every host.
//!
//! The programs are told what to do through files in their working
//! directory (`target`, the descriptor; `argv`, the child's command) and
//! report through files, because a machine that interprets a program takes
//! no arguments for it and keeps its output for a record. On linux the
//! compiled programs also run under `taskset` on four CPUs.
//!
//! lupin does not resolve the names yet; it is held to that, by version,
//! until its mirror is paired.
#![cfg(unix)]

mod lane_exit;
mod test_cpus;

use std::io::{Read as _, Write as _};
use std::net::{TcpListener, TcpStream};
use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd, RawFd};
use std::os::unix::net::{UnixDatagram, UnixListener, UnixStream};
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::OnceLock;

fn wolf() -> &'static str {
    lane_exit::wolf()
}

fn scratch(test: &str) -> PathBuf {
    let d = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join("socket_handoff")
        .join(test);
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(d.join("target_dir")).expect("scratch dir");
    d
}

fn fixture(name: &str) -> PathBuf {
    let p = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/socket_handoff")
        .join(name);
    assert!(p.is_file(), "fixture missing: {}", p.display());
    p
}

/// One way to run a fixture: its label and its command line.
#[derive(Clone)]
struct Lane {
    label: String,
    argv: Vec<String>,
}

/// The compiled program of `name`, built once a test process.
fn build(name: &str, release: bool) -> Option<PathBuf> {
    static DIR: OnceLock<PathBuf> = OnceLock::new();
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let dir = DIR.get_or_init(|| scratch("bin"));
    let _one = LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let tier = if release { "release" } else { "native" };
    let exe = dir.join(format!("{name}-{tier}"));
    if exe.is_file() {
        return Some(exe);
    }
    let mut cmd = Command::new(wolf());
    cmd.arg("build")
        .arg(fixture(&format!("{name}.lu")))
        .arg("--no-cache")
        .arg("-o")
        .arg(&exe);
    if release {
        cmd.arg("--release");
    }
    let out = cmd.output().expect("wolf build runs");
    if lane_exit::skipped(&out, lane_exit::Machine::tier(release), "wolf build") {
        return None;
    }
    assert!(
        out.status.success(),
        "wolf build {name} ({tier}): {}",
        String::from_utf8_lossy(&out.stderr)
    );
    Some(exe)
}

fn checked(name: &str) -> Lane {
    Lane {
        label: "checked".into(),
        argv: vec![
            wolf().into(),
            "conform-run".into(),
            "--checked".into(),
            "--json".into(),
            fixture(&format!("{name}.lu")).display().to_string(),
        ],
    }
}

fn compiled(name: &str) -> Vec<Lane> {
    let mut lanes = Vec::new();
    for release in [false, true] {
        let Some(exe) = build(name, release) else {
            continue;
        };
        let tier = if release { "release" } else { "native" };
        let argv = vec![exe.display().to_string()];
        if let Some(pin) = test_cpus::pin(4, module_path!()) {
            let mut pinned = vec![
                pin.taskset.display().to_string(),
                "-c".into(),
                pin.list.clone(),
            ];
            pinned.extend(argv.iter().cloned());
            lanes.push(Lane {
                label: format!("{tier}, {}", pin.label()),
                argv: pinned,
            });
        }
        lanes.push(Lane {
            label: tier.into(),
            argv,
        });
    }
    lanes
}

fn every(name: &str) -> Vec<Lane> {
    let mut lanes = vec![checked(name)];
    lanes.extend(compiled(name));
    lanes
}

/// `lane` in `dir` with 0 on `stdin` and, above 2, only what `hand` names
/// as `(number, descriptor)`: neither this process's descriptors nor the
/// test runner's reach the program.
fn run(lane: &Lane, dir: &Path, stdin: Stdio, hand: &[(RawFd, RawFd)]) -> Output {
    // Above every number a row hands over, under macOS's limit of 256.
    const STAGE: RawFd = 100;
    const MAX: usize = 16;
    assert!(hand.len() <= MAX);
    let mut to = [(-1, -1); MAX];
    to[..hand.len()].copy_from_slice(hand);
    let n = hand.len();
    let mut cmd = Command::new(&lane.argv[0]);
    cmd.args(&lane.argv[1..]).current_dir(dir).stdin(stdin);
    // SAFETY: between fork and exec the closure makes only system calls on
    // a fixed array.
    unsafe {
        cmd.pre_exec(move || {
            let mut staged = [-1; MAX];
            for i in 0..n {
                staged[i] = libc::fcntl(to[i].1, libc::F_DUPFD, STAGE);
                if staged[i] < 0 {
                    return Err(std::io::Error::last_os_error());
                }
            }
            for i in 0..n {
                // A fresh number keeps no close-on-exec flag.
                if libc::dup2(staged[i], to[i].0) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
            }
            for fd in 3..1024 {
                if !to[..n].iter().any(|&(at, _)| at == fd) {
                    libc::close(fd);
                }
            }
            Ok(())
        });
    }
    cmd.output().expect("the program runs")
}

/// What the program printed, from its own standard output or the record's;
/// anything but a clean end fails with all of it.
fn printed(lane: &Lane, out: &Output) -> String {
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    let all = || format!("{text}\n{}", String::from_utf8_lossy(&out.stderr));
    if lane.label != "checked" {
        assert_eq!(
            out.status.code(),
            Some(0),
            "{}: {:?}\n{}",
            lane.label,
            out.status,
            all()
        );
        return text;
    }
    let rec: serde_json::Value = text
        .lines()
        .rev()
        .find_map(|l| {
            l.find('{')
                .and_then(|i| serde_json::from_str(l[i..].trim()).ok())
        })
        .unwrap_or_else(|| panic!("checked: no record: {}", all()));
    assert_eq!(
        rec["verdict"].as_str(),
        Some("exit(0)"),
        "checked: {}",
        all()
    );
    rec["stdout_inline"].as_str().unwrap_or("").to_string()
}

fn hung_up(left: &[u8]) -> UnixStream {
    let (ours, mut theirs) = UnixStream::pair().expect("a pair");
    theirs.write_all(left).expect("bytes left behind");
    ours
}

/// Every machine hands a connection to every machine, at 3 and at 0. The
/// child answers twice, a second adoption is `io`, a program it started
/// afterwards holds no copy (the parent reads `closed` while it lives), and
/// on 0 standard input is at its end while a message waits on the socket.
#[test]
fn every_machine_hands_a_connection_to_every_machine() {
    let mut ran = 0;
    for target in [3, 0] {
        for parent in every("parent") {
            for child in every("child") {
                let what = format!("{} to {} at {target}", parent.label, child.label);
                let dir = scratch(&format!("handoff-{}", what.replace([' ', ',', '/'], "-")));
                std::fs::write(dir.join("target"), target.to_string()).unwrap();
                std::fs::write(dir.join("argv"), child.argv.join("\n")).unwrap();
                let out = run(&parent, &dir, Stdio::null(), &[]);
                let _ = printed(&parent, &out);
                let read = |f: &str| std::fs::read_to_string(dir.join(f)).unwrap_or_default();
                assert_eq!(
                    read("parent.out"),
                    "first answer: got one\nsecond answer: got two\n\
                     after its close: closed\nchild: 0\n",
                    "{what}: the parent\n{}{}",
                    String::from_utf8_lossy(&out.stdout),
                    String::from_utf8_lossy(&out.stderr)
                );
                let input = if target == 0 {
                    "standard input: eof\n"
                } else {
                    ""
                };
                assert_eq!(
                    read("child.out"),
                    format!(
                        "again: io\n{input}the other side saw the close: true\n\
                         the program it started: 0\n"
                    ),
                    "{what}: the child"
                );
                eprintln!("handed over: {what}");
                ran += 1;
            }
        }
    }
    assert!(ran >= 2, "the checked machine alone is two");
}

/// What every kind of descriptor answers, with the host's number, and what
/// a connection whose other end has gone does: adopts, reads what was left,
/// then `closed`, and every kind of write is `closed` with the program
/// still running.
#[test]
fn each_kind_of_descriptor_has_its_row() {
    for lane in every("rows") {
        let dir = scratch(&format!(
            "rows-{}",
            lane.label.replace([' ', ',', '/'], "-")
        ));
        let file = std::fs::File::create(dir.join("five")).unwrap();
        let (pipe, _w) = std::io::pipe().unwrap();
        let listener = UnixListener::bind(dir.join("l")).unwrap();
        let (dgram, _d) = UnixDatagram::pair().unwrap();
        // SAFETY: a fresh descriptor this test owns.
        let fresh = unsafe {
            let fd = libc::socket(libc::AF_UNIX, libc::SOCK_STREAM, 0);
            assert!(fd >= 0);
            libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
            OwnedFd::from_raw_fd(fd)
        };
        let (ten, mut far) = UnixStream::pair().unwrap();
        // The adopter sets its own mode, whatever it was left: the checked
        // machine's sockets block, a compiled program's do not.
        let blocks = lane.label == "checked";
        ten.set_nonblocking(blocks).unwrap();
        let eleven = hung_up(b"left");
        let tl = TcpListener::bind("127.0.0.1:0").unwrap();
        let tcp = TcpStream::connect(tl.local_addr().unwrap()).unwrap();
        let (_t, _) = tl.accept().unwrap();
        // The far end of 10 closes when it is told to.
        let closer = std::thread::spawn(move || {
            far.set_read_timeout(Some(std::time::Duration::from_secs(120)))
                .unwrap();
            let mut b = [0u8; 9];
            let r = far.read_exact(&mut b);
            (r.is_ok(), b)
        });
        let hand = [
            (5, file.as_raw_fd()),
            (6, pipe.as_raw_fd()),
            (7, listener.as_raw_fd()),
            (8, dgram.as_raw_fd()),
            (9, fresh.as_raw_fd()),
            (10, ten.as_raw_fd()),
            (11, eleven.as_raw_fd()),
            (12, tcp.as_raw_fd()),
        ];
        let out = run(&lane, &dir, Stdio::null(), &hand);
        let got = printed(&lane, &out);
        let (nsock, nconn, badf) = (libc::ENOTSOCK, libc::ENOTCONN, libc::EBADF);
        let want = format!(
            "file: io {nsock}\npipe: io {nsock}\nlistener: io {nconn}\ndatagram: io 0\n\
             never connected: io {nconn}\nnot open: io {badf}\n\
             the file after its refusal: written\n\
             a file handle's descriptor: io 0\n10 twice: io 0\n10 as a file: refused\n\
             10, its end closed: closed\nwrites to it: closed closed closed\n\
             10 after the close: io {badf}\n\
             11, closed before: left then closed\nwrites to it: closed closed closed\n\
             tcp: adopted\nits own adopted: 0\nits own still work: ok"
        );
        assert_eq!(got.trim_end(), want, "{}", lane.label);
        assert_eq!(std::fs::read(dir.join("five")).unwrap(), b"kept");
        // SAFETY: a flag read. The mode is the socket's, not the number's,
        // so this process's copy shows what the program set.
        let mode = unsafe { libc::fcntl(ten.as_raw_fd(), libc::F_GETFL) };
        assert_eq!(mode & libc::O_NONBLOCK == 0, blocks, "{}", lane.label);
        // This process's own end is open until here, so the program's close
        // was not what the far end read.
        drop(ten);
        assert_eq!(
            closer.join().unwrap(),
            (true, *b"close now"),
            "{}",
            lane.label
        );
    }
}

/// `read_line` may have read past its line, so 0 is not adopted after it,
/// and the connection is still standard input.
#[test]
fn a_connection_read_ahead_is_not_adopted() {
    for lane in every("read_ahead") {
        let dir = scratch(&format!(
            "ahead-{}",
            lane.label.replace([' ', ',', '/'], "-")
        ));
        let conn = OwnedFd::from(hung_up(b"first\nsecond\n"));
        let out = run(&lane, &dir, Stdio::from(conn), &[]);
        assert_eq!(
            printed(&lane, &out).trim_end(),
            "io\nstill there: true",
            "{}",
            lane.label
        );
    }
}

/// A program started with 0 closed: `io` on every machine. The host's
/// number is `EBADF` in a compiled program; the checked machine is a Rust
/// program, whose runtime opens the null device there first, so it is
/// `ENOTSOCK` (`[os.proc.adopt.stream]`).
#[test]
fn a_closed_zero_is_io() {
    for lane in every("closed_zero") {
        let dir = scratch(&format!(
            "zero-{}",
            lane.label.replace([' ', ',', '/'], "-")
        ));
        let mut cmd = Command::new(&lane.argv[0]);
        cmd.args(&lane.argv[1..]).current_dir(&dir);
        // SAFETY: one system call between fork and exec.
        unsafe {
            cmd.pre_exec(|| {
                libc::close(0);
                Ok(())
            });
        }
        let out = cmd.output().expect("the program runs");
        let n = if lane.label == "checked" {
            libc::ENOTSOCK
        } else {
            libc::EBADF
        };
        assert_eq!(
            std::fs::read_to_string(dir.join("zero.out")).unwrap_or_default(),
            format!("io {n}"),
            "{}: {out:?}",
            lane.label
        );
    }
}

/// `os_exec` places a socket too: the program that replaced the first
/// adopts it, in the same process, and reads what was written before.
#[test]
fn an_exec_hands_a_connection_over() {
    for target in [3, 0] {
        for from in every("exec_from") {
            for to in every("exec_to") {
                let what = format!("{} to {} at {target}", from.label, to.label);
                let dir = scratch(&format!("exec-{}", what.replace([' ', ',', '/'], "-")));
                std::fs::write(dir.join("target"), target.to_string()).unwrap();
                std::fs::write(dir.join("argv"), to.argv.join("\n")).unwrap();
                let out = run(&from, &dir, Stdio::null(), &[]);
                assert_eq!(
                    std::fs::read_to_string(dir.join("exec.out")).unwrap_or_default(),
                    "left: before the exec\nthen: closed\nsame process: true\n",
                    "{what}: {}{}",
                    String::from_utf8_lossy(&out.stdout),
                    String::from_utf8_lossy(&out.stderr)
                );
            }
        }
    }
}

/// A file handle and a net handle with one number are two sources.
#[test]
fn the_mark_chooses_the_socket() {
    for lane in every("which") {
        let dir = scratch(&format!(
            "which-{}",
            lane.label.replace([' ', ',', '/'], "-")
        ));
        let out = run(&lane, &dir, Stdio::null(), &[]);
        assert_eq!(
            printed(&lane, &out).trim_end(),
            "the same number: true\n3: not a socket\n3 with the mark: a socket",
            "{}",
            lane.label
        );
    }
}

/// A write to a peer that hung up is `closed` on every connection, and
/// never the end of the program, whose `SIGPIPE` has its default action.
#[test]
fn a_peer_that_hung_up_never_ends_the_program() {
    for lane in every("hung_up") {
        let dir = scratch(&format!(
            "hung-{}",
            lane.label.replace([' ', ',', '/'], "-")
        ));
        let out = run(&lane, &dir, Stdio::null(), &[]);
        let mut want = String::new();
        for how in ["plain", "gathered", "counted"] {
            for kind in ["TCP", "TCP, accepted", "Unix", "Unix, accepted"] {
                want += &format!("{kind}, {how}: closed\n");
            }
        }
        assert_eq!(
            printed(&lane, &out).trim_end(),
            want + "lived",
            "{}",
            lane.label
        );
    }
}

/// A pair at the descriptor limit is `io` with the host's `EMFILE`, and a
/// failure keeps neither end.
#[test]
fn a_pair_at_the_descriptor_limit_keeps_nothing() {
    for lane in every("limit") {
        let dir = scratch(&format!(
            "limit-{}",
            lane.label.replace([' ', ',', '/'], "-")
        ));
        let mut cmd = Command::new(&lane.argv[0]);
        cmd.args(&lane.argv[1..])
            .current_dir(&dir)
            .stdin(Stdio::null());
        // SAFETY: two system calls on a local record between fork and exec.
        unsafe {
            cmd.pre_exec(|| {
                let mut r = libc::rlimit {
                    rlim_cur: 0,
                    rlim_max: 0,
                };
                if libc::getrlimit(libc::RLIMIT_NOFILE, &mut r) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                r.rlim_cur = r.rlim_max.min(200);
                if libc::setrlimit(libc::RLIMIT_NOFILE, &r) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let out = cmd.output().expect("the program runs");
        assert_eq!(
            printed(&lane, &out).trim_end(),
            format!(
                "one left: 50 refusals, number {}\nthe one is still there: true\ntwo left: true",
                libc::EMFILE
            ),
            "{}",
            lane.label
        );
    }
}

/// wolf-lang#1517: a program's own listener is not one it inherited. The
/// checked machine refuses the listener call by name, so this is the
/// compiled programs' row.
#[test]
fn a_programs_own_listener_is_not_adopted() {
    for lane in compiled("own_listener") {
        let dir = scratch(&format!("own-{}", lane.label.replace([' ', ',', '/'], "-")));
        let out = run(&lane, &dir, Stdio::null(), &[]);
        assert_eq!(
            printed(&lane, &out).trim_end(),
            "adopted: 0\nserved",
            "{}",
            lane.label
        );
    }
}

/// The lupin releases that predate the mirror of these two names.
const PRE_MIRROR_LUPIN: &[&str] = &["0.1.63", "0.1.64"];

fn sibling_lupin() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("LUPIN") {
        let p = PathBuf::from(p);
        return p.is_file().then_some(p);
    }
    let mut dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    while dir.pop() {
        let candidate = dir.join("../wolf-interp/target/release/lupin");
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

/// lupin on the pair's corpus row: a release before its mirror does not
/// resolve the name; any other answers the row as every machine does.
#[test]
fn lupin_refuses_the_pair_by_name_or_agrees() {
    let Some(lupin) = sibling_lupin() else {
        assert!(
            std::env::var_os("WOLF_PAIRING_REQUIRE_SIBLING").is_none(),
            "WOLF_PAIRING_REQUIRE_SIBLING is set and no sibling lupin was found"
        );
        eprintln!("SKIP: no sibling lupin on this box (set LUPIN)");
        return;
    };
    let entry = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../corpus/net/pair_round_trip.lu");
    let out = Command::new(&lupin)
        .arg("conform-run")
        .arg(&entry)
        .arg("--json")
        .current_dir(scratch("lupin"))
        .output()
        .expect("lupin runs");
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    let rec: serde_json::Value = text
        .lines()
        .rev()
        .find_map(|l| serde_json::from_str(l.trim()).ok())
        .unwrap_or_else(|| panic!("lupin: no record: {text}"));
    let version = rec["impl_version"].as_str().unwrap_or("");
    let verdict = rec["verdict"].as_str().unwrap_or("");
    if PRE_MIRROR_LUPIN.contains(&version) {
        assert_eq!(verdict, "unsupported", "lupin {version}: {text}");
    } else {
        assert_eq!(verdict, "exit(0)", "lupin {version}: {text}");
    }
}
