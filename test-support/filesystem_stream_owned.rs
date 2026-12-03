//! Allocation census shared only by the two standalone test executables.
use crate::host::Directory;
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

thread_local! {
    static COUNTS: Cell<(bool, usize, usize)> = const { Cell::new((false, 0, 0)) };
}
struct Tracked;
fn added(n: usize) {
    let _ = COUNTS.try_with(|c| {
        let (on, live, peak) = c.get();
        if on {
            let live = live.saturating_add(n);
            c.set((on, live, peak.max(live)));
        }
    });
}
fn removed(n: usize) {
    let _ = COUNTS.try_with(|c| {
        let (on, live, peak) = c.get();
        if on {
            c.set((on, live.saturating_sub(n), peak));
        }
    });
}
// SAFETY: every operation delegates the identical allocation/layout
// contract to System. The observer is allocation-free thread-local Cell
// arithmetic, disabled outside the one measured test thread.
unsafe impl GlobalAlloc for Tracked {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: forwarded GlobalAlloc preconditions.
        let p = unsafe { System.alloc(layout) };
        if !p.is_null() {
            added(layout.size());
        }
        p
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        // SAFETY: forwarded GlobalAlloc preconditions.
        let p = unsafe { System.alloc_zeroed(layout) };
        if !p.is_null() {
            added(layout.size());
        }
        p
    }
    unsafe fn dealloc(&self, p: *mut u8, layout: Layout) {
        removed(layout.size());
        // SAFETY: forwarded GlobalAlloc ownership/layout preconditions.
        unsafe { System.dealloc(p, layout) };
    }
    unsafe fn realloc(&self, p: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        // SAFETY: forwarded GlobalAlloc ownership/layout/size preconditions.
        let out = unsafe { System.realloc(p, layout, size) };
        if !out.is_null() {
            removed(layout.size());
            added(size);
        }
        out
    }
}
#[global_allocator]
static ALLOCATOR: Tracked = Tracked;

#[test]
fn directory_stream_constant_owned_memory() {
    match std::env::var("WOLF_FILESYSTEM_STREAM_LARGE") {
        Err(std::env::VarError::NotPresent) => {
            eprintln!(
                "SKIP directory-stream-constant-owned-memory reason=requires-capped-linux-take"
            );
            return;
        }
        Ok(value) => assert_eq!(value, "1", "REFUSED invalid large-census selector"),
        Err(_) => panic!("REFUSED invalid large-census selector"),
    }
    let limit: u64 = std::fs::read_to_string("/sys/fs/cgroup/memory.max")
        .expect("REFUSED large census needs a cgroup v2 memory limit")
        .trim()
        .parse()
        .expect("REFUSED large census needs a finite memory limit");
    assert!(
        limit <= 12 * 1024 * 1024 * 1024,
        "REFUSED large census needs a limit at most 12 GiB"
    );
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/stream-owned-census")
        .join(std::process::id().to_string());
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let mut previous = 0;
    for count in [1000, 10000, 100000] {
        for i in previous..count {
            std::fs::write(root.join(format!("entry-{i:06}")), b"x").unwrap();
        }
        COUNTS.with(|c| c.set((true, 0, 0)));
        let mut d = Directory::open(root.to_str().unwrap()).unwrap();
        let mut seen = 0;
        while let Some(name) = d.next_name().unwrap() {
            assert!(!name.is_empty());
            seen += 1;
        }
        d.close().unwrap();
        let (_, live, peak) = COUNTS.with(|c| {
            let v = c.get();
            c.set((false, 0, 0));
            v
        });
        assert_eq!(seen, count);
        assert!(
            peak <= 32768 && live == 0,
            "FAIL directory-stream-constant-owned-memory entries={count} live={live} peak={peak}"
        );
        eprintln!(
            "PASS directory-stream-constant-owned-memory entries={count} live={live} peak={peak} fixed={}",
            std::mem::size_of::<Directory>()
        );
        previous = count;
    }
    std::fs::remove_dir_all(root).unwrap();
}
