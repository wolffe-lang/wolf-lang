//! Standalone controls against the native and independently compiled checked
//! host adapters. The fallback trait models the existing allocating stream
//! proxy until the real inherent inventory/borrowed-record methods exist.
//! Inherent methods take precedence without changing these assertions.

use crate::host::{Directory, Failure};
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::fs::File;
use std::os::fd::AsRawFd;

thread_local! {
    static ALLOCATED: Cell<Option<usize>> = const { Cell::new(None) };
}
struct Observed;
// SAFETY: System receives every identical allocator operation. Observation is
// allocation-free thread-local arithmetic, active only around the measured call.
unsafe impl GlobalAlloc for Observed {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let p = unsafe { System.alloc(layout) };
        if !p.is_null() {
            let _ = ALLOCATED.try_with(|c| c.set(c.get().map(|n| n + layout.size())));
        }
        p
    }
    unsafe fn dealloc(&self, p: *mut u8, layout: Layout) {
        unsafe { System.dealloc(p, layout) };
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        let p = unsafe { System.alloc_zeroed(layout) };
        if !p.is_null() {
            let _ = ALLOCATED.try_with(|c| c.set(c.get().map(|n| n + layout.size())));
        }
        p
    }
    unsafe fn realloc(&self, p: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        let p = unsafe { System.realloc(p, layout, size) };
        if !p.is_null() {
            let _ = ALLOCATED.try_with(|c| c.set(c.get().map(|n| n + size)));
        }
        p
    }
}
#[global_allocator]
static ALLOCATOR: Observed = Observed;

#[allow(dead_code)]
struct LegacyInventory {
    directory: Directory,
    limits: [i64; 4],
    entries: i64,
    bytes: i64,
    scanned: i64,
}
#[allow(dead_code)]
impl LegacyInventory {
    fn next_name(&mut self) -> Result<Option<Vec<u8>>, Failure> {
        let Some(name) = self.directory.next_name()? else {
            return Ok(None);
        };
        self.scanned += 1;
        if self.scanned > self.limits[3]
            || self.entries >= self.limits[0]
            || name.len() as i64 > self.limits[2]
            || name.len() as i64 > self.limits[1] - self.bytes
        {
            return Err(Failure::new("budget"));
        }
        self.entries += 1;
        self.bytes += name.len() as i64;
        Ok(Some(name))
    }
    fn file(&self) -> &File {
        self.directory.file()
    }
    fn replace_file_for_test(&mut self, file: File) {
        self.directory.replace_file_for_test(file);
    }
    fn close(self) -> Result<(), Failure> {
        // The older inventory Drop path discarded close errors.
        let _ = self.directory.close();
        Ok(())
    }
}
#[allow(dead_code)]
trait LegacyProxy {
    fn with_next_record<R>(&mut self, f: impl FnOnce(&[u8]) -> R) -> Result<Option<R>, Failure>;
    fn into_inventory(self, limits: [i64; 4]) -> LegacyInventory;
    fn open_at(fd: libc::c_int) -> Result<Directory, Failure>;
}
impl LegacyProxy for Directory {
    fn open_at(_: libc::c_int) -> Result<Directory, Failure> {
        Err(Failure::new("unsupported"))
    }
    fn with_next_record<R>(&mut self, f: impl FnOnce(&[u8]) -> R) -> Result<Option<R>, Failure> {
        self.next_name().map(|n| n.map(|n| f(&n)))
    }
    fn into_inventory(self, limits: [i64; 4]) -> LegacyInventory {
        LegacyInventory {
            directory: self,
            limits,
            entries: 0,
            bytes: 0,
            scanned: 0,
        }
    }
}

fn root(row: &str) -> std::path::PathBuf {
    let p = std::path::Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("inventory-controls")
        .join(row);
    let _ = std::fs::remove_dir_all(&p);
    std::fs::create_dir_all(&p).unwrap();
    p
}
fn verify(row: &str, ok: bool, why: &str) {
    if !ok {
        eprintln!("FAIL {row} {why}");
        panic!("inventory control failed");
    }
    eprintln!("PASS {row}");
}
fn synthetic(row: &str, names: &[&[u8]]) -> Directory {
    let p = root(row);
    Directory::synthetic_for_test(File::open(&p).unwrap(), names)
}

#[test]
fn fs_cursor_from_owned_directory() {
    let row = "fs_cursor_from_owned_directory";
    let p = root(row);
    std::fs::create_dir(p.join("source")).unwrap();
    std::fs::write(p.join("source/inside"), b"x").unwrap();
    let held = File::open(p.join("source")).unwrap();
    std::fs::rename(p.join("source"), p.join("moved")).unwrap();
    std::fs::create_dir(p.join("source")).unwrap();
    std::fs::write(p.join("source/replacement"), b"y").unwrap();
    let result = Directory::open_at(held.as_raw_fd());
    verify(
        row,
        result.is_ok(),
        "shared backend cannot open independently from a held directory",
    );
    let mut d = result.unwrap();
    let mut names = Vec::new();
    while let Some(name) = d.next_name().unwrap() {
        names.push(name);
    }
    verify(
        row,
        names == vec![b"inside".to_vec()],
        "directory path replacement redirected descriptor enumeration",
    );
}

#[test]
fn fs_cursor_borrowed_record_before_filter() {
    let row = "fs_cursor_borrowed_record_before_filter";
    let mut d = synthetic(row, &[b".", b"a"]);
    ALLOCATED.with(|c| c.set(Some(0)));
    let result = d.with_next_record(|n| n == b".");
    let allocated = ALLOCATED.with(|c| c.replace(None).unwrap());
    verify(
        row,
        result == Ok(Some(true)) && allocated == 0,
        "record was filtered or copied before adapter policy",
    );
}

#[test]
fn fs_cursor_admission_before_name_copy() {
    let row = "fs_cursor_admission_before_name_copy";
    let mut c = synthetic(row, &[b"one-name"]).into_inventory([0, 255, 255, 8]);
    ALLOCATED.with(|c| c.set(Some(0)));
    let result = c.next_name();
    let allocated = ALLOCATED.with(|c| c.replace(None).unwrap());
    verify(
        row,
        result == Err(Failure::new("budget")) && allocated == 0,
        "refused entry allocated name storage",
    );
}

#[test]
fn fs_cursor_scan_records_before_filter() {
    let row = "fs_cursor_scan_records_before_filter";
    let mut c = synthetic(row, &[b".", b"a"]).into_inventory([8, 255, 255, 1]);
    let first = c.next_name();
    let second = c.next_name();
    verify(
        row,
        first == Err(Failure::new("budget")) && second == Err(Failure::new("budget")),
        "dot records did not consume the sticky scan budget",
    );
}

#[test]
fn fs_cursor_backend_failure_is_sticky_io() {
    let row = "fs_cursor_backend_failure_is_sticky_io";
    let p = root(row);
    std::fs::write(p.join("regular"), b"not a directory").unwrap();
    let mut d = Directory::open(p.to_str().unwrap()).unwrap();
    d.replace_file_for_test(File::open(p.join("regular")).unwrap());
    let mut c = d.into_inventory([8, 255, 255, 8]);
    let first = c.next_name();
    c.replace_file_for_test(File::open(&p).unwrap());
    let second = c.next_name();
    verify(
        row,
        matches!(
            first,
            Err(Failure {
                tag: "io",
                errno: libc::ENOTDIR
            })
        ) && second == Err(Failure::new("io")),
        "enumeration error was reclassified or recovered instead of latching inventory io",
    );
}

#[test]
fn fs_cursor_close_error_is_reported() {
    let row = "fs_cursor_close_error_is_reported";
    let c = synthetic(row, &[]).into_inventory([8, 255, 255, 8]);
    let fd = c.file().as_raw_fd();
    // SAFETY: this fixture exclusively owns the descriptor, and immediately
    // consumes its owner through explicit close without allocating/reusing fds.
    let closed = unsafe { libc::close(fd) };
    let result = c.close();
    verify(
        row,
        closed == 0
            && matches!(
                result,
                Err(Failure {
                    errno: libc::EBADF,
                    ..
                })
            ),
        "owned close error was discarded",
    );
}
