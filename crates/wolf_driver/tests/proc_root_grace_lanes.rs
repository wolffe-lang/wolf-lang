//! Linked root shutdown gives all surviving procs one ceiling, not a fixed dwell.
//! Prediction against the old runtime: C, C callback, the Wolf loop and the
//! shared grace hit the child's watchdog after readiness; the stalled PTY
//! cannot finish writing the restore bytes. Main return, main fault, the
//! fast C release and the draining PTY are controls and keep their outcomes.

#![cfg(any(target_os = "linux", target_os = "macos"))]

mod lane_exit;

use std::fs::{self, File};
use std::io::{ErrorKind, Read};
use std::os::fd::{AsRawFd, FromRawFd};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const WATCHDOG: Duration = Duration::from_secs(4);
const POLL: Duration = Duration::from_millis(5);

fn link(dir: &Path, release: bool) -> Option<PathBuf> {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/proc_root_grace");
    let mut wolf = Command::new(lane_exit::wolf());
    wolf.current_dir(dir)
        .arg("build")
        .arg(fixture.join("main.lu"))
        .args([
            "--emit=obj",
            "--error-limit=0",
            "--no-cache",
            "-o",
            "wolf.o",
        ]);
    if release {
        wolf.arg("--release");
    }
    let out = wolf.output().expect("wolf runs");
    if lane_exit::skipped(&out, lane_exit::Machine::tier(release), "root grace") {
        return None;
    }
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let mut objects: Vec<_> = fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|e| e == "o"))
        .collect();
    objects.sort();
    assert!(!objects.is_empty(), "wolf emitted no objects");
    let exe = dir.join("grace");
    let mut cc = Command::new(std::env::var_os("CC").unwrap_or_else(|| "cc".into()));
    cc.args(["-O2", "-pthread", "-o"])
        .arg(&exe)
        .arg(fixture.join("peer.c"))
        .args(objects)
        .arg(lane_exit::runtime())
        .arg("-lm");
    if cfg!(target_os = "linux") {
        cc.arg("-ldl");
    }
    let out = cc.output().expect("C linker runs");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    Some(exe)
}

struct Pty {
    master: File,
    slave: File,
}

impl Pty {
    fn new() -> Self {
        let (mut master, mut slave) = (-1, -1);
        // SAFETY: valid output pointers with no request for name, mode or size.
        assert_eq!(
            unsafe {
                libc::openpty(
                    &mut master,
                    &mut slave,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                )
            },
            0,
            "openpty: {}",
            std::io::Error::last_os_error()
        );
        // SAFETY: openpty just allocated two distinct fds for this test.
        let this = unsafe {
            Self {
                master: File::from_raw_fd(master),
                slave: File::from_raw_fd(slave),
            }
        };
        // SAFETY: these fds belong to this test, not to its terminal.
        unsafe {
            assert_eq!(libc::fcntl(master, libc::F_SETFD, libc::FD_CLOEXEC), 0);
            assert_eq!(libc::fcntl(slave, libc::F_SETFD, libc::FD_CLOEXEC), 0);
            assert_eq!(libc::fcntl(master, libc::F_SETFL, libc::O_NONBLOCK), 0);
            let mut mode = this.mode();
            mode.c_lflag |= libc::ICANON | libc::ECHO;
            assert_eq!(libc::tcsetattr(slave, libc::TCSANOW, &mode), 0);
        }
        this
    }

    fn mode(&self) -> libc::termios {
        // SAFETY: termios is all integers; tcgetattr fills a writable termios.
        unsafe {
            let mut mode: libc::termios = std::mem::zeroed();
            assert_eq!(libc::tcgetattr(self.slave.as_raw_fd(), &mut mode), 0);
            mode
        }
    }

    fn fill(&self) {
        let fd = self.slave.as_raw_fd();
        // SAFETY: fd belongs to this test; it sets blocking mode back before
        // opening the trigger, and the master never reads until exit.
        unsafe {
            let flags = libc::fcntl(fd, libc::F_GETFL);
            assert!(flags >= 0);
            assert_eq!(libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK), 0);
            let blank = [b'.'; 4096];
            for _ in 0..256 {
                if libc::write(fd, blank.as_ptr().cast(), blank.len()) < 0 {
                    assert_eq!(
                        std::io::Error::last_os_error().kind(),
                        ErrorKind::WouldBlock
                    );
                    // A full large write can be refused while a short write
                    // still fits. Fill to the last byte.
                    for _ in 0..blank.len() {
                        if libc::write(fd, blank.as_ptr().cast(), 1) < 0 {
                            assert_eq!(
                                std::io::Error::last_os_error().kind(),
                                ErrorKind::WouldBlock
                            );
                            assert_eq!(libc::fcntl(fd, libc::F_SETFL, flags), 0);
                            return;
                        }
                    }
                }
            }
            panic!("PTY output failed to fill within 1 MiB");
        }
    }

    /// Hold the terminal's output, or let it go again. A refused write alone
    /// does not show a full terminal: Linux moves what was written on to the
    /// master in the background, which can make room after the refusal.
    fn hold(&self, held: bool) {
        let action = if held { libc::TCOOFF } else { libc::TCOON };
        // SAFETY: the test's own terminal, which is not its controlling one.
        assert_eq!(unsafe { libc::tcflow(self.slave.as_raw_fd(), action) }, 0);
    }

    fn read(&mut self) -> Vec<u8> {
        let mut bytes = Vec::new();
        match self.master.read_to_end(&mut bytes) {
            Ok(_) => (),
            Err(e) if e.kind() == ErrorKind::WouldBlock => (),
            Err(e) => panic!("pty read: {e}"),
        }
        bytes
    }
}

struct Reap(Child);

impl Drop for Reap {
    fn drop(&mut self) {
        if !matches!(self.0.try_wait(), Ok(Some(_))) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

fn one(exe: &Path, dir: &Path, name: &str) -> Result<Duration, String> {
    let gate = dir.join("trigger");
    let stdout = dir.join("stdout");
    let stderr = dir.join("stderr");
    fs::create_dir_all(dir.join("home")).unwrap();
    let mut pty = name.starts_with("pty-").then(Pty::new);
    let initial_mode = pty.as_ref().map(Pty::mode);
    let mut child = Reap(
        Command::new(exe)
            .arg(name)
            .current_dir(dir)
            .env("WOLF_ROOT_GRACE_GATE", &gate)
            .env("HOME", dir.join("home"))
            .env("SHELL", "/bin/sh")
            .stdin(
                pty.as_ref()
                    .map_or_else(Stdio::null, |p| p.slave.try_clone().unwrap().into()),
            )
            .stdout(File::create(&stdout).unwrap())
            .stderr(File::create(&stderr).unwrap())
            .spawn()
            .unwrap(),
    );
    let read_out = || fs::read_to_string(&stdout).unwrap();
    let read_err = || fs::read_to_string(&stderr).unwrap();
    let started = Instant::now();
    while read_out() != "ready\n" {
        if child.0.try_wait().unwrap().is_some() || started.elapsed() >= WATCHDOG {
            return Err(format!(
                "never ready: stdout={:?} stderr={:?}",
                read_out(),
                read_err()
            ));
        }
        std::thread::sleep(POLL);
    }
    if let Some(pty) = &pty {
        let raw = pty.mode();
        if raw.c_lflag & (libc::ICANON | libc::ECHO) != 0 {
            return Err("child did not enter raw mode".into());
        }
        if name == "pty-stalled" {
            pty.fill();
            pty.hold(true);
        }
    }
    let trigger = Instant::now();
    File::create(&gate).unwrap();
    let status = loop {
        if let Some(status) = child.0.try_wait().unwrap() {
            break status;
        }
        if trigger.elapsed() >= WATCHDOG {
            return Err(format!(
                "watchdog after readiness: stdout={:?} stderr={:?}",
                read_out(),
                read_err()
            ));
        }
        std::thread::sleep(POLL);
    };
    let elapsed = trigger.elapsed();
    let (code, cleanup) = match name {
        "return" => (7, false),
        "fault" => (134, false),
        "fast" | "shared" | "pty-stalled" | "pty-normal" => (121, true),
        _ => (121, false),
    };
    let out = read_out();
    let err = read_err();
    if status.code() != Some(code)
        || out
            != if cleanup {
                "ready\nC released\n"
            } else {
                "ready\n"
            }
    {
        return Err(format!(
            "expected {code}, C cleanup={cleanup}; {status}, stdout={out:?}, stderr={err:?}"
        ));
    }
    if code == 121 && !err.contains("root supervisor domain died") {
        return Err(format!("lost the linked-death report: {err:?}"));
    }
    if let (Some(pty), Some(before)) = (&mut pty, initial_mode) {
        if name == "pty-stalled" {
            pty.hold(false); // so that the read below sees all it took
        }
        let after = pty.mode();
        let flags = |m: libc::termios| {
            (
                m.c_iflag & (libc::IXON | libc::ICRNL | libc::ISTRIP),
                m.c_oflag & (libc::OPOST | libc::ONLCR),
                m.c_lflag & (libc::ICANON | libc::ECHO | libc::ISIG | libc::IEXTEN),
            )
        };
        if flags(after) != flags(before) {
            return Err("terminal mode not restored at exit".into());
        }
        if name == "pty-normal" {
            let bytes = pty.read();
            if bytes != b"LEFT\r\n" && bytes != b"LEFT\n" {
                return Err(format!(
                    "terminal restore bytes lost or duplicated: {bytes:?}"
                ));
            }
        } else if pty.read().contains(&b'L') {
            return Err("terminal accepted restore bytes on a full queue".into());
        }
    }
    // Timed acceptance runs only on the Linux record host. A watchdog is
    // always used; the Mac must prove correctness, not a timing verdict.
    if cfg!(target_os = "linux") && std::env::var_os("WOLF_ROOT_GRACE_TIME").is_some() {
        let waits = matches!(name, "ffi" | "callback" | "spin" | "shared" | "pty-stalled");
        let good = if waits {
            (Duration::from_millis(400)..Duration::from_millis(760)).contains(&elapsed)
        } else {
            elapsed < Duration::from_millis(380)
        };
        if !good {
            return Err(format!(
                "wrong grace duration: {elapsed:?} (deadline path={waits})"
            ));
        }
    }
    Ok(elapsed)
}

#[test]
fn linked_root_shutdown() {
    let base = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("proc_root_grace");
    let mut failures = Vec::new();
    for release in [false, true] {
        let tier = if release { "release" } else { "native" };
        let build = base.join(tier);
        if build.exists() {
            fs::remove_dir_all(&build).unwrap();
        }
        fs::create_dir_all(&build).unwrap();
        let Some(exe) = link(&build, release) else {
            continue;
        };
        for name in [
            "ffi",
            "callback",
            "spin",
            "fast",
            "shared",
            "return",
            "fault",
            "pty-stalled",
            "pty-normal",
        ] {
            let row = format!("root-grace-{tier}-{name}");
            match one(&exe, &build.join(name), name) {
                Ok(elapsed) => println!("PASS {row} elapsed_ms={}", elapsed.as_millis()),
                Err(e) => {
                    println!("FAIL {row}: {e}");
                    failures.push(row);
                }
            }
        }
    }
    assert!(failures.is_empty(), "failed rows: {failures:?}");
}
