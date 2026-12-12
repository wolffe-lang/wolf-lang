//! Real runtime calls validate the event source before any borrow can use it.
//! Setup, assertion formatting and printing stay outside observation windows.
#![cfg(feature = "payload-observe")]

use std::ffi::c_void;
use wolf_rt::list::{
    __wolf_rt_list_len, __wolf_rt_list32_copy, __wolf_rt_list32_copy_block, __wolf_rt_list32_new,
    __wolf_rt_list32_push, __wolf_rt_list32_read, __wolf_rt_list32_write,
};
use wolf_rt::native::{
    __wolf_rt_region_alloc, __wolf_rt_region_ambient_enter, __wolf_rt_region_ambient_leave,
    __wolf_rt_region_free, __wolf_rt_region_new,
};
use wolf_rt::payload_observer::{Counts, observe};

struct Region {
    handle: *mut c_void,
    previous: *mut c_void,
}

impl Region {
    fn enter() -> Self {
        let handle = __wolf_rt_region_new();
        // SAFETY: this guard keeps the new region live until the ambient slot
        // has been restored, including during assertion unwinding.
        let previous = unsafe { __wolf_rt_region_ambient_enter(handle) };
        Self { handle, previous }
    }
}

impl Drop for Region {
    fn drop(&mut self) {
        // SAFETY: the matching enter saved previous; no list escapes this guard.
        unsafe {
            __wolf_rt_region_ambient_leave(self.previous);
            __wolf_rt_region_free(self.handle);
        }
    }
}

fn list(n: i64) -> i64 {
    let xs = __wolf_rt_list32_new(8);
    for value in 0..n {
        // SAFETY: xs has eight-byte elements and value is a live i64.
        unsafe { __wolf_rt_list32_push(xs, 8, &value as *const i64 as i64) };
    }
    xs
}

fn read(xs: i64, index: i64) -> i64 {
    let mut value = 0i64;
    // SAFETY: helpers only receive live eight-byte lists.
    assert_eq!(
        unsafe { __wolf_rt_list32_read(xs, index, 8, &mut value as *mut i64 as i64) },
        1
    );
    value
}

fn write(xs: i64, index: i64, value: i64) {
    // SAFETY: helpers only receive live eight-byte lists.
    assert_eq!(
        unsafe { __wolf_rt_list32_write(xs, index, 8, &value as *const i64 as i64) },
        1
    );
}

fn sum(xs: i64, n: i64, repeats: i64) -> i64 {
    let mut total = 0;
    for _ in 0..repeats {
        for i in 0..n {
            total += read(xs, i);
        }
    }
    total
}

fn copy_control() {
    for n in [4, 64, 4096] {
        let xs = list(n);
        for repeats in [1, 128] {
            let ((ys, original, copied), counts) = observe(|| {
                // SAFETY: xs is a live eight-byte list.
                let ys = unsafe { __wolf_rt_list32_copy(xs, 8) };
                write(ys, 0, 7);
                let original = sum(xs, n, repeats);
                let copied = sum(ys, n, repeats);
                (ys, original, copied)
            });
            assert_ne!(xs, ys);
            assert_eq!(original, repeats * n * (n - 1) / 2);
            assert_eq!(copied, original + 7 * repeats);
            assert_eq!(read(xs, 0), 0);
            assert_eq!(read(ys, 0), 7);
            assert_eq!(
                counts,
                Counts {
                    allocations: 2,
                    copy_calls: 1,
                    copied_elements: n as u64
                },
                "a materialized independent copy must fire all three counters: n={n}, reads={repeats}"
            );
        }
    }
}

#[test]
fn payload_copy_control_root() {
    copy_control();
}

#[test]
fn payload_copy_control_region() {
    let _region = Region::enter();
    copy_control();
}

#[test]
fn payload_copy_empty_control() {
    let _region = Region::enter();
    let xs = list(0);
    let (ys, counts) = observe(|| {
        // SAFETY: xs is a live eight-byte list, including when empty.
        unsafe { __wolf_rt_list32_copy(xs, 8) }
    });
    assert_ne!(xs, ys);
    assert_eq!(unsafe { __wolf_rt_list_len(ys) }, 0);
    assert_eq!(
        counts,
        Counts {
            allocations: 1,
            copy_calls: 1,
            copied_elements: 0
        }
    );
}

#[test]
fn payload_read_zero() {
    let _region = Region::enter();
    for n in [4, 64, 4096] {
        let xs = list(n);
        for repeats in [1, 128] {
            let (total, counts) = observe(|| sum(xs, n, repeats));
            assert_eq!(total, repeats * n * (n - 1) / 2);
            assert_eq!(counts, Counts::default(), "n={n}, reads={repeats}");
            assert_eq!(read(xs, 0), 0);
        }
    }
}

#[test]
fn payload_allocation_reuses_chunk() {
    let region = Region::enter();
    // SAFETY: the region remains live for both allocations. Warm its chunk first.
    let first = unsafe { __wolf_rt_region_alloc(region.handle, 16) };
    let (second, counts) = observe(|| unsafe { __wolf_rt_region_alloc(region.handle, 16) });
    assert_eq!(
        second as usize - first as usize,
        16,
        "same chunk's next grant"
    );
    assert_eq!(
        counts,
        Counts {
            allocations: 1,
            ..Counts::default()
        }
    );
}

#[test]
fn payload_window_isolation() {
    let _region = Region::enter();
    let xs = list(4);
    let (other, counts) = observe(|| {
        // The child opts into its own window. Its payload events must not leak
        // into this thread's window even though both windows overlap in time.
        std::thread::spawn(|| {
            let _region = Region::enter();
            let xs = list(64);
            let (_, counts) = observe(|| unsafe { __wolf_rt_list32_copy(xs, 8) });
            counts
        })
        .join()
        .unwrap()
    });
    assert_eq!(counts, Counts::default());
    assert_eq!(
        other,
        Counts {
            allocations: 2,
            copy_calls: 1,
            copied_elements: 64
        }
    );
    let (_, own) = observe(|| unsafe { __wolf_rt_list32_copy(xs, 8) });
    assert_eq!(
        own,
        Counts {
            allocations: 2,
            copy_calls: 1,
            copied_elements: 4
        }
    );
    // A second interval starts empty, excluding setup and previous intervals.
    assert_eq!(observe(|| ()).1, Counts::default());
}

#[test]
fn payload_window_rejects_nesting() {
    let _region = Region::enter();
    let xs = list(4);
    let (nested, counts) = observe(|| {
        let nested = std::panic::catch_unwind(|| observe(|| ())).is_err();
        // The refused inner window must not disable the still-live outer one.
        unsafe { __wolf_rt_list32_copy(xs, 8) };
        nested
    });
    assert!(
        nested,
        "nested windows must be refused rather than overwrite counters"
    );
    assert_eq!(
        counts,
        Counts {
            allocations: 2,
            copy_calls: 1,
            copied_elements: 4
        }
    );
}

#[test]
fn payload_window_recovers_after_unwind() {
    let _region = Region::enter();
    let xs = list(4);
    let failed = std::panic::catch_unwind(|| {
        observe(|| {
            unsafe { __wolf_rt_list32_copy(xs, 8) };
            panic!("unwind the measured operation");
        })
    });
    assert!(failed.is_err());
    let (_, counts) = observe(|| unsafe { __wolf_rt_list32_copy(xs, 8) });
    assert_eq!(
        counts,
        Counts {
            allocations: 2,
            copy_calls: 1,
            copied_elements: 4
        }
    );
}

#[test]
fn payload_map_copy_control() {
    use wolf_rt::map::{
        __wolf_rt_map_copy, __wolf_rt_map_get, __wolf_rt_map_new, __wolf_rt_map_set,
    };
    let _region = Region::enter();
    for n in [4, 64, 4096] {
        let map = __wolf_rt_map_new(0, 8, 8, 8, 16);
        for key in 0..n {
            let entry = [i64::from(key), i64::from(key) + 1];
            // SAFETY: a pair of i64 cells matches the map's declared layout.
            unsafe { __wolf_rt_map_set(map, entry.as_ptr() as i64) };
        }
        let ((copied, original, changed), counts) = observe(|| {
            // SAFETY: map is live and every entry/probe has the declared layout.
            unsafe {
                let copied = __wolf_rt_map_copy(map);
                let entry = [0i64, 7];
                __wolf_rt_map_set(copied, entry.as_ptr() as i64);
                let mut original = [0i64, 0];
                let mut changed = [0i64, 0];
                assert_eq!(__wolf_rt_map_get(map, original.as_mut_ptr() as i64), 1);
                assert_eq!(__wolf_rt_map_get(copied, changed.as_mut_ptr() as i64), 1);
                (copied, original[1], changed[1])
            }
        });
        assert_ne!(copied, map);
        assert_eq!((original, changed), (1, 7));
        assert_eq!(
            counts,
            Counts {
                allocations: 3,
                copy_calls: 1,
                copied_elements: n as u64
            }
        );
    }
}

/// wolf-lang#1377 (`[mem.list.copy-within]`): a range copy is ONE block
/// copy of exactly the elements it moves, and allocates nothing, however
/// many elements move.
#[test]
fn payload_range_copy_is_one_block_and_allocates_nothing() {
    let _region = Region::enter();
    for n in [4, 64, 4096] {
        let xs = list(n);
        let ((), counts) = observe(|| {
            // SAFETY: `1..n` and `0` are inside the domain of a list of
            // `n` eight-byte elements.
            unsafe { __wolf_rt_list32_copy_block(xs, 1, n, 0, 8) }
        });
        assert_eq!(read(xs, 0), 1);
        assert_eq!(read(xs, n - 2), n - 1);
        assert_eq!(read(xs, n - 1), n - 1);
        assert_eq!(
            counts,
            Counts {
                allocations: 0,
                copy_calls: 1,
                copied_elements: (n - 1) as u64
            }
        );
    }
}

#[test]
fn payload_slice_copy_control() {
    let _region = Region::enter();
    for n in [4, 64, 4096] {
        let xs = list(n);
        let ((ys, original, copied), counts) = observe(|| {
            // SAFETY: the full range is in bounds and xs has i64 elements.
            let ys = unsafe { wolf_rt::list::__wolf_rt_list32_slice(xs, 0, n, 8) };
            write(ys, 0, 7);
            (ys, sum(xs, n, 1), sum(ys, n, 1))
        });
        assert_ne!(ys, xs);
        assert_eq!(original, n * (n - 1) / 2);
        assert_eq!(copied, original + 7);
        assert_eq!(
            counts,
            Counts {
                allocations: 2,
                copy_calls: 1,
                copied_elements: n as u64
            }
        );
    }
}

#[test]
fn payload_string_materialize_control() {
    let _region = Region::enter();
    for n in [4, 64, 4096] {
        let bytes = vec![b'a'; n];
        let mut pair = [0i64; 2];
        let (_, counts) = observe(|| {
            // SAFETY: bytes is valid UTF-8 and pair holds the two-word result.
            unsafe {
                wolf_rt::str::__wolf_rt_str_repeat(
                    bytes.as_ptr() as i64,
                    n as i64,
                    1,
                    pair.as_mut_ptr() as i64,
                );
            }
        });
        assert_eq!(pair[1], n as i64);
        assert_ne!(pair[0], bytes.as_ptr() as i64);
        // SAFETY: repeat returned a live buffer of pair[1] bytes in this region.
        assert_eq!(
            unsafe { std::slice::from_raw_parts(pair[0] as *const u8, n) },
            bytes
        );
        assert_eq!(
            counts,
            Counts {
                allocations: 1,
                copy_calls: 1,
                copied_elements: n as u64
            }
        );
    }
}

#[test]
fn payload_split_window_copy_control() {
    use wolf_rt::payload_observer::Window;
    let _region = Region::enter();
    let xs = list(4);
    let window = Window::start();
    // SAFETY: xs is a live list of i64 elements in this region.
    let ys = unsafe { __wolf_rt_list32_copy(xs, 8) };
    write(ys, 0, 7);
    let original = sum(xs, 4, 1);
    let copied = sum(ys, 4, 1);
    let counts = window.finish();
    assert_eq!((original, copied), (6, 13));
    assert_eq!(
        counts,
        Counts {
            allocations: 2,
            copy_calls: 1,
            copied_elements: 4
        }
    );
}

#[test]
fn payload_split_window_rejects_nesting() {
    use wolf_rt::payload_observer::Window;
    let window = Window::start();
    let nested = std::panic::catch_unwind(|| observe(|| ())).is_err();
    drop(window);
    assert!(
        nested,
        "a split interval and a closure interval share one active window"
    );
    assert_eq!(observe(|| ()).1, Counts::default());
}

#[test]
fn payload_map_pairs_copy_control() {
    use wolf_rt::map::{__wolf_rt_map_new, __wolf_rt_map_pairs, __wolf_rt_map_set};
    let _region = Region::enter();
    for n in [4i64, 64, 4096] {
        let map = __wolf_rt_map_new(0, 8, 8, 8, 16);
        for key in 0..n {
            let entry = [key, key + 1];
            // SAFETY: each i64 pair matches the map's declared entry layout.
            unsafe { __wolf_rt_map_set(map, entry.as_ptr() as i64) };
        }
        let (pair, counts) = observe(|| {
            // SAFETY: map and its copied pairs are live; all slots are i64 pairs.
            unsafe {
                let pairs = __wolf_rt_map_pairs(map);
                let changed = [0i64, 7];
                __wolf_rt_map_set(map, changed.as_ptr() as i64);
                let mut pair = [0i64; 2];
                assert_eq!(
                    __wolf_rt_list32_read(pairs, 0, 16, pair.as_mut_ptr() as i64),
                    1
                );
                pair
            }
        });
        assert_eq!(
            pair,
            [0, 1],
            "copy remains independent of its changed source"
        );
        assert_eq!(
            counts,
            Counts {
                allocations: 2,
                copy_calls: 1,
                copied_elements: n as u64
            }
        );
    }
}
