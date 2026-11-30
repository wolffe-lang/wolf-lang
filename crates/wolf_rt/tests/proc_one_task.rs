//! wolf-lang#1249 step 3: a proc is one task. While its body is parked,
//! the task dump lists `proc-main:<name>` and nothing else; no second task
//! waits to reap it. Its own test binary, so the dump holds this row's
//! tasks alone.

#![cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::time::{Duration, Instant};

use wolf_rt::task::{Chan, ProcExit, ProcOutcome, dump, kill, monitor, spawn_proc};

#[test]
fn a_proc_spawns_one_task() {
    let parked = Arc::new(AtomicBool::new(false));
    let p = parked.clone();
    let w = spawn_proc("one", move |_| {
        let ch = Chan::new(0);
        p.store(true, SeqCst);
        let _ = ch.recv();
        ProcOutcome::Value(0)
    });
    let deadline = Instant::now() + Duration::from_secs(10);
    while !parked.load(SeqCst) {
        assert!(Instant::now() < deadline, "the proc never parked");
        std::thread::sleep(Duration::from_millis(2));
    }
    let text = dump();
    let m = monitor(w).expect("a live proc");
    kill(w).expect("a live proc");
    assert_eq!(
        ProcExit::decode(m.recv().expect("the monitor delivers")),
        ProcExit::Killed
    );
    assert!(text.contains("'proc-main:one'"), "dump:\n{text}");
    assert!(
        !text.contains("proc-reaper:"),
        "a second task waits to reap the proc:\n{text}"
    );
    let tasks = text
        .lines()
        .filter(|l| l.trim_start().starts_with("task #"))
        .count();
    assert_eq!(tasks, 1, "one task in all:\n{text}");
}
