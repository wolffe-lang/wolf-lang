//! wolf-lang#1249: an idle worker trims its stack only when it has been
//! idle for a while, never on a park that work ends at once.
//!
//! The trim gives back the part of a worker's stack more than 64 KiB
//! below the frame it parks in, with `madvise(MADV_FREE)`. Until this
//! change it ran at EVERY park, so a pool handing short tasks back and
//! forth made about two `madvise` calls per proc, with the TLB
//! shootdowns they bring on a multi-cpu host. The rule now
//! (`pool::idle_sleep`, driven at a fixed clock by the unit rows beside
//! it) trims once a worker has stayed parked with no work for the retire
//! window, 50 ms.
//!
//! Two rows, in their own test binary so the process-wide pool and the
//! runtime's counts are this file's alone. They run one at a time (a
//! deep task's later trim must not land inside the busy row's count):
//!
//! - `busy_parks_make_no_madvise`: a pool kept busy with batches of empty
//!   tasks parks again and again and makes no `madvise` at all.
//! - `an_idle_worker_trims_a_deep_stack`: the property that keeps the
//!   rule honest. A worker that ran a task 1 MiB deep and then has
//!   nothing to do still gives those pages back, by a polled deadline.

#![cfg(unix)]

use std::sync::atomic::{AtomicU64, Ordering::SeqCst};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use wolf_rt::task::{ExitReason, counters, idle_parks, scope, stack_madvise_calls};

/// The rows share one pool and one count; they take turns.
static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());

/// A pause of the harness itself this long between two batches could let
/// a worker sit idle for the whole window, which the rule allows to trim:
/// such a run is not evidence either way and is taken again.
const STALL: Duration = Duration::from_millis(25);

#[test]
fn busy_parks_make_no_madvise() {
    let _turn = ONE_AT_A_TIME.lock().unwrap_or_else(|p| p.into_inner());
    scope("warm", |s| s.spawn("warm", |_| ExitReason::Normal)).expect("warm");
    let (target, ..) = counters();
    let per = 4 * target;
    let batches = 2_000;
    for attempt in 1..=3 {
        let (m0, i0) = (stack_madvise_calls(), idle_parks());
        let mut last = Instant::now();
        let mut worst = Duration::ZERO;
        for _ in 0..batches {
            scope("batch", |s| {
                for _ in 0..per {
                    s.spawn("empty", |_| ExitReason::Normal);
                }
            })
            .expect("batch");
            let now = Instant::now();
            worst = worst.max(now - last);
            last = now;
        }
        let (madvise, parks) = (stack_madvise_calls() - m0, idle_parks() - i0);
        eprintln!(
            "REPORT idle_trim busy attempt {attempt}: target {target}, {batches} batches of {per}, \
             {parks} idle parks, {madvise} madvise, longest batch {worst:?}"
        );
        if worst >= STALL {
            continue;
        }
        assert!(
            parks >= 500,
            "the workers went idle between batches ({parks} idle parks in {batches} batches): \
             without parks this row proves nothing"
        );
        assert_eq!(
            madvise, 0,
            "{parks} idle parks of a busy pool made {madvise} madvise calls: a park that work \
             ends at once must not trim (wolf-lang#1249)"
        );
        return;
    }
    panic!(
        "three runs each had a batch {STALL:?} or longer: the harness stalled, nothing was read"
    );
}

/// Touch 1 MiB of this thread's stack, page by page, and record where.
#[inline(never)]
fn touch_deep(at: &Mutex<(usize, usize)>) {
    let mut buf = [0u8; 1 << 20];
    buf.iter_mut().step_by(4096).for_each(|b| *b = 1);
    std::hint::black_box(&mut buf);
    let lo = buf.as_ptr() as usize;
    *at.lock().unwrap() = (lo, lo + buf.len());
}

/// The stack mapping holding `addr`, from `/proc/self/smaps`: its pages
/// that are resident and not marked free (`Rss` minus `LazyFree`), in KiB.
#[cfg(target_os = "linux")]
fn committed_kib(addr: usize) -> Option<u64> {
    let smaps = std::fs::read_to_string("/proc/self/smaps").ok()?;
    let mut inside = false;
    let (mut rss, mut lazy) = (None, None);
    for line in smaps.lines() {
        let head = line.split_whitespace().next().unwrap_or("");
        if let Some((a, b)) = head.split_once('-')
            && let (Ok(a), Ok(b)) = (usize::from_str_radix(a, 16), usize::from_str_radix(b, 16))
        {
            if inside {
                break;
            }
            inside = a <= addr && addr < b;
            continue;
        }
        if inside {
            let kib = |l: &str| {
                l.split_whitespace()
                    .nth(1)
                    .and_then(|n| n.parse::<u64>().ok())
            };
            if line.starts_with("Rss:") {
                rss = kib(line);
            } else if line.starts_with("LazyFree:") {
                lazy = kib(line);
            }
        }
    }
    Some(rss? - lazy.unwrap_or(0))
}

#[test]
fn an_idle_worker_trims_a_deep_stack() {
    let _turn = ONE_AT_A_TIME.lock().unwrap_or_else(|p| p.into_inner());
    let at = Arc::new(Mutex::new((0usize, 0usize)));
    let before = Arc::new(AtomicU64::new(0));
    let (at2, before2) = (at.clone(), before.clone());
    scope("deep", |s| {
        s.spawn("deep", move |_| {
            touch_deep(&at2);
            // Read here, on the worker, before it can park and trim.
            before2.store(stack_madvise_calls(), SeqCst);
            ExitReason::Normal
        })
    })
    .expect("deep");
    let (lo, hi) = *at.lock().unwrap();
    assert!(hi > lo, "the deep task recorded its range");
    let start = Instant::now();
    let deadline = start + Duration::from_secs(5);
    loop {
        let trimmed = stack_madvise_calls() > before.load(SeqCst);
        #[cfg(target_os = "linux")]
        let committed = committed_kib(lo + (hi - lo) / 2);
        #[cfg(target_os = "linux")]
        let given_back = trimmed && committed.is_some_and(|k| k <= 512);
        #[cfg(not(target_os = "linux"))]
        let given_back = trimmed;
        if given_back {
            eprintln!(
                "REPORT idle_trim deep: given back {:?} after the task ended",
                start.elapsed()
            );
            return;
        }
        if Instant::now() >= deadline {
            #[cfg(target_os = "linux")]
            panic!(
                "a worker idle for 5 s after a task 1 MiB deep kept its stack: trimmed {trimmed}, \
                 {committed:?} KiB still committed in the mapping (at most 512 wanted)"
            );
            #[cfg(not(target_os = "linux"))]
            panic!("a worker idle for 5 s after a task 1 MiB deep made no madvise");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}
