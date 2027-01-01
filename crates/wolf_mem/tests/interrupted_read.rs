//! A read of an opened file that a signal interrupts is asked again on the
//! checked machine too (`[os.fs.interrupt]`).
//!
//! The machine runs inside this process, on a thread of its own, so the test
//! installs a handler that does not restart calls and sends the signal to
//! that thread while the program's read waits on a fifo. Linux only: it finds
//! the thread by name under `/proc`. The compiled machines'
//! rows are `crates/wolf_driver/tests/interrupted_read_lanes.rs`.

#![cfg(target_os = "linux")]

use std::io::Write as _;
use std::path::Path;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use wolf_mem::ubcheck::{self, Budget, Verdict};
use wolf_sema::{AliasTable, MemoryLoader, resolve_package_with, typecheck_package_with};

/// How often the handler ran.
static ARRIVED: AtomicUsize = AtomicUsize::new(0);

/// One program at a time: the count is the process's.
static ALONE: Mutex<()> = Mutex::new(());

const SIGNAL: i32 = libc::SIGUSR2;

const PROGRAM: &str = r#"
fn main() -> !int {
    let sink = fs_create("/dev/null")?
    let fd = fs_open("FIFO")?
    let got = CALL else |_| {
        print("failed, os_error {os_error()}")
        return 1
    }
    fs_close(sink)?
    print("read {COUNT} bytes")
    0
}
"#;

extern "C" fn arrived(_: i32) {
    ARRIVED.fetch_add(1, Ordering::SeqCst);
}

fn run(src: &str) -> ubcheck::RunOutcome {
    let mut ml = MemoryLoader::new("interrupted");
    ml.add_file(&[], "main.lu", src);
    let res = resolve_package_with(&mut ml, &AliasTable::default(), true).expect("root loads");
    let tc = typecheck_package_with(&res.package, true);
    assert!(tc.not_yet.is_empty(), "typechecks fully: {:?}", tc.not_yet);
    assert!(!tc.has_errors(), "typechecks clean: {:?}", tc.diagnostics);
    ubcheck::run_checked_with_input(&res.package, &tc, Budget::default(), "")
        .expect("the program is within the executable surface")
}

/// The machine's threads, by the name the machine gives its first one.
fn machine_threads() -> Vec<i32> {
    std::fs::read_dir("/proc/self/task")
        .expect("the process's threads")
        .filter_map(|t| {
            let t = t.ok()?;
            let name = std::fs::read_to_string(t.path().join("comm")).ok()?;
            (name.trim_end() == "wolf-checked").then(|| t.file_name().to_str()?.parse().ok())?
        })
        .collect()
}

/// Whether the thread is parked in the kernel, as a waiting read is.
fn asleep(tid: i32) -> bool {
    std::fs::read_to_string(format!("/proc/self/task/{tid}/stat"))
        .is_ok_and(|s| s.rsplit(')').next().is_some_and(|r| r.starts_with(" S")))
}

fn asks_again(case: &str, call: &str, count: &str) {
    let _alone = ALONE.lock().unwrap_or_else(|p| p.into_inner());
    // SAFETY: a zeroed sigaction with a handler that only adds to an atomic,
    // and no SA_RESTART: a call the signal interrupts answers EINTR.
    unsafe {
        let mut act: libc::sigaction = std::mem::zeroed();
        act.sa_sigaction = arrived as extern "C" fn(i32) as libc::sighandler_t;
        assert_eq!(libc::sigaction(SIGNAL, &act, std::ptr::null_mut()), 0);
    }
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("interrupted_read");
    std::fs::create_dir_all(&dir).expect("scratch dir");
    let fifo = dir.join(case);
    let _ = std::fs::remove_file(&fifo);
    let made = std::process::Command::new("mkfifo")
        .arg(&fifo)
        .status()
        .expect("mkfifo runs");
    assert!(made.success(), "mkfifo {}", fifo.display());
    let src = PROGRAM
        .replace("FIFO", fifo.to_str().expect("UTF-8"))
        .replace("CALL", call)
        .replace("COUNT", count);
    let before = ARRIVED.load(Ordering::SeqCst);
    let out = std::thread::scope(|scope| {
        let machine = scope.spawn(|| run(&src));
        // The program's open parks until this one, and this one until it.
        let mut writer = std::fs::OpenOptions::new()
            .write(true)
            .open(&fifo)
            .expect("the fifo's writer");
        for _ in 0..5 {
            std::thread::sleep(Duration::from_millis(100));
            for tid in machine_threads() {
                if asleep(tid) {
                    // SAFETY: a signal this test handles, to a thread of this
                    // process; one that has ended is refused with ESRCH.
                    unsafe { libc::syscall(libc::SYS_tgkill, libc::getpid(), tid, SIGNAL) };
                }
            }
        }
        std::thread::sleep(Duration::from_millis(100));
        // A program whose read failed has closed its end.
        let _ = writer.write_all(b"hi\n");
        drop(writer);
        machine.join().expect("the machine's thread")
    });
    let _ = std::fs::remove_file(&fifo);
    assert!(
        ARRIVED.load(Ordering::SeqCst) > before,
        "no signal reached the machine while it read"
    );
    assert_eq!(out.stdout, "read 3 bytes\n", "{case}: {:?}", out.verdict);
    assert!(matches!(out.verdict, Verdict::Exit(0)), "{:?}", out.verdict);
}

#[test]
fn checked_read_asks_again() {
    asks_again("read", "fs_read(fd, 64)", "got.len");
}

#[test]
fn checked_read_chunk_asks_again() {
    asks_again("read_chunk", "fs_read_chunk(fd, 64)", "got.len");
}

#[test]
fn checked_copy_chunk_asks_again() {
    asks_again("copy_chunk", "fs_copy_chunk(fd, sink, 64)", "got");
}
