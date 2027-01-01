//! A read the host interrupts for a signal is asked again, on an opened
//! file as on a standard stream (`[os.fs.interrupt]`). Standard input is
//! read after a `read_line`, which puts a buffer in front of it.
//!
//! The runtime's own handlers restart a read, so a wolf program meets
//! `EINTR` only when something else in the process asks otherwise. Here the
//! program does, with the C library's `siginterrupt`. The read is parked on a
//! fifo; five `SIGHUP`s arrive, then the bytes. The program reports that the
//! signal arrived, so a run that delivered none does not pass.
//!
//! native and release only: the checked machine has no C membrane, and its
//! row is `crates/wolf_mem/tests/interrupted_read.rs`.

#![cfg(unix)]

mod lane_exit;

use std::io::{BufRead as _, BufReader, Read as _, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

const DIR: &str = "interrupted_read_lanes";

fn wolf() -> &'static str {
    lane_exit::wolf()
}

/// `text` as `main.lu` in a directory of its own.
fn source(case: &str, text: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(DIR).join(case);
    std::fs::create_dir_all(&dir).expect("scratch dir");
    let file = dir.join("main.lu");
    std::fs::write(&file, text).expect("main.lu");
    file
}

fn build(file: &Path, release: bool) -> PathBuf {
    let exe = file.with_file_name(match (release, cfg!(windows)) {
        (false, false) => "native",
        (true, false) => "release",
        (false, true) => "native.exe",
        (true, true) => "release.exe",
    });
    let mut cmd = Command::new(wolf());
    cmd.arg("build")
        .arg(file)
        .arg("--no-cache")
        .arg("-o")
        .arg(&exe);
    if release {
        cmd.arg("--release");
    }
    let out = cmd.output().expect("wolf build runs");
    assert!(
        out.status.success(),
        "wolf build (release={release}): {}",
        String::from_utf8_lossy(&out.stderr)
    );
    exe
}

const PROGRAM: &str = r#"
extern "c" fn siginterrupt(sig: i32, flag: i32) -> i32

fn main() -> !int {
    let a = env_args()
    os_signal_listen(1)?
    if a[2] == "interrupt" {
        // # Safety: SIGHUP is 1 on linux and macOS; no pointer crosses.
        unsafe { let _ = siginterrupt(1, 1) }
    }
    var fd = 0
    if a[0] == "stdin" {
        let _ = read_line()?
    } else {
        fd = fs_open(a[0])?
    }
    print("reading")
    var n = 0
    if a[1] == "chunk" {
        let got = fs_read_chunk(fd, 64) else |_| {
            print("failed, os_error {os_error()}")
            return 1
        }
        n = got.len
    } else if a[1] == "copy" {
        let sink = fs_create("/dev/null")?
        n = fs_copy_chunk(fd, sink, 64) else |_| {
            print("failed, os_error {os_error()}")
            return 1
        }
    } else {
        let got = fs_read(fd, 64) else |_| {
            print("failed, os_error {os_error()}")
            return 1
        }
        n = got.len
    }
    print("read {n} bytes, signal {os_signal_poll(1)?}")
    0
}
"#;

/// The program's lines after `reading`, for one source, call and handler.
fn run(exe: &Path, stdin: bool, call: &str, handler: &str) -> String {
    let fifo = exe.with_extension(format!("{call}-{handler}"));
    let _ = std::fs::remove_file(&fifo);
    let made = Command::new("mkfifo").arg(&fifo).status().expect("mkfifo");
    assert!(made.success(), "mkfifo {}", fifo.display());
    let mut program = Command::new(exe);
    if stdin {
        program.arg("stdin").stdin(Stdio::piped());
    } else {
        program.arg(&fifo);
    }
    let mut child = program
        .args([call, handler])
        .stdout(Stdio::piped())
        .spawn()
        .expect("the program runs");
    // The program's open parks until this one, and this one until it.
    let mut writer: Box<dyn Write> = if stdin {
        let mut pipe = child.stdin.take().expect("piped");
        pipe.write_all(b"a line\n").expect("the first line");
        Box::new(pipe)
    } else {
        let fifo = std::fs::OpenOptions::new().write(true).open(&fifo);
        Box::new(fifo.expect("the fifo's writer"))
    };
    let mut out = BufReader::new(child.stdout.take().expect("piped"));
    let mut line = String::new();
    out.read_line(&mut line).expect("a line");
    assert_eq!(line, "reading\n");
    for _ in 0..5 {
        std::thread::sleep(Duration::from_millis(100));
        let sent = Command::new("kill")
            .args(["-HUP", &child.id().to_string()])
            .stderr(Stdio::null())
            .status()
            .expect("kill runs");
        // A program whose read failed has ended: its line says so.
        if !sent.success() {
            break;
        }
    }
    std::thread::sleep(Duration::from_millis(100));
    // The failed program has closed its end: the write may be refused, or
    // raise the SIGPIPE Rust ignores.
    let _ = writer.write_all(b"hi\n");
    drop(writer);
    let mut rest = String::new();
    out.read_to_string(&mut rest).expect("the rest");
    child.wait().expect("the program ends");
    let _ = std::fs::remove_file(&fifo);
    rest
}

fn asks_again(stdin: bool, call: &str, release: bool) {
    let tier = if release { "release" } else { "native" };
    let from = if stdin { "stdin" } else { "file" };
    let exe = build(&source(&format!("{from}_{call}_{tier}"), PROGRAM), release);
    for handler in ["restart", "interrupt"] {
        assert_eq!(
            run(&exe, stdin, call, handler),
            "read 3 bytes, signal 1\n",
            "{call} read of {from}, {handler} handler, {tier}"
        );
    }
}

#[test]
fn native_read_asks_again() {
    asks_again(false, "text", false);
}

#[test]
fn native_read_chunk_asks_again() {
    asks_again(false, "chunk", false);
}

#[test]
fn native_copy_chunk_asks_again() {
    asks_again(false, "copy", false);
}

#[test]
fn native_stdin_read_asks_again() {
    asks_again(true, "text", false);
}

#[test]
fn native_stdin_read_chunk_asks_again() {
    asks_again(true, "chunk", false);
}

#[test]
fn native_stdin_copy_chunk_asks_again() {
    asks_again(true, "copy", false);
}

#[test]
fn release_read_asks_again() {
    asks_again(false, "text", true);
}

#[test]
fn release_read_chunk_asks_again() {
    asks_again(false, "chunk", true);
}

#[test]
fn release_copy_chunk_asks_again() {
    asks_again(false, "copy", true);
}

#[test]
fn release_stdin_read_asks_again() {
    asks_again(true, "text", true);
}

#[test]
fn release_stdin_read_chunk_asks_again() {
    asks_again(true, "chunk", true);
}

#[test]
fn release_stdin_copy_chunk_asks_again() {
    asks_again(true, "copy", true);
}
