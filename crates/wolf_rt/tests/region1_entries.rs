//! The four published region entries (`[abi.native.region]`) called as Rust
//! functions, on every platform the runtime builds for. The C side of the
//! same contract is `crates/wolf_driver/tests/region_entries_abi.rs`.

use core::ffi::c_void;
use std::sync::{Mutex, MutexGuard};

use wolf_rt::list::{__wolf_rt_list32_new, __wolf_rt_list32_push};
use wolf_rt::map::__wolf_rt_map_new;
use wolf_rt::native::{__wolf_rt_region_ambient_leave, live_region_bytes, region_bytes};
use wolf_rt::published_region::{
    __wolf_rt_map1_enter, __wolf_rt_region1_enter, __wolf_rt_region1_free, __wolf_rt_region1_new,
};

// The signatures the chapter declares. A changed one does not compile.
const _: extern "C" fn() -> *mut c_void = __wolf_rt_region1_new;
const _: unsafe extern "C" fn(*mut c_void) -> *mut c_void = __wolf_rt_region1_enter;
const _: unsafe extern "C" fn(*mut c_void) = __wolf_rt_region1_free;
const _: unsafe extern "C" fn(*const c_void) -> *mut c_void = __wolf_rt_map1_enter;
const _: unsafe extern "C" fn(*mut c_void) = __wolf_rt_region_ambient_leave;

/// The live byte count is the process's, so the tests take turns.
fn turn() -> MutexGuard<'static, ()> {
    static TURN: Mutex<()> = Mutex::new(());
    TURN.lock().unwrap_or_else(|e| e.into_inner())
}

/// Place a list of one element in the ambient region.
fn place() {
    let word = 7i64;
    // SAFETY: a fresh list of 8-byte elements and one readable word.
    unsafe { __wolf_rt_list32_push(__wolf_rt_list32_new(8), 8, &raw const word as i64) };
}

#[test]
fn new_makes_an_empty_region() {
    let _turn = turn();
    let live = live_region_bytes();
    let a = __wolf_rt_region1_new();
    let b = __wolf_rt_region1_new();
    assert!(!a.is_null() && !b.is_null() && a != b);
    // SAFETY: two live regions, never entered.
    unsafe {
        assert_eq!((region_bytes(a), region_bytes(b)), (0, 0));
        assert_eq!(live_region_bytes(), live);
        __wolf_rt_region1_free(a);
        __wolf_rt_region1_free(b);
    }
}

#[test]
fn enter_answers_the_previous_region() {
    let _turn = turn();
    let a = __wolf_rt_region1_new();
    let b = __wolf_rt_region1_new();
    // SAFETY: live regions, each enter matched by a leave, last first.
    unsafe {
        let root = __wolf_rt_region1_enter(a);
        assert!(root.is_null());
        assert_eq!(__wolf_rt_region1_enter(b), a);
        assert_eq!(__wolf_rt_region1_enter(core::ptr::null_mut()), b);
        __wolf_rt_region_ambient_leave(b);
        let before = (region_bytes(a), region_bytes(b));
        place();
        assert_eq!(region_bytes(a), before.0);
        assert!(region_bytes(b) > before.1);
        __wolf_rt_region_ambient_leave(a);
        __wolf_rt_region_ambient_leave(root);
        __wolf_rt_region1_free(a);
        __wolf_rt_region1_free(b);
    }
}

#[test]
fn free_returns_the_storage() {
    let _turn = turn();
    let live = live_region_bytes();
    let r = __wolf_rt_region1_new();
    // SAFETY: a live region, left before it is freed.
    unsafe {
        let prev = __wolf_rt_region1_enter(r);
        place();
        __wolf_rt_region_ambient_leave(prev);
        assert!(live_region_bytes() > live);
        __wolf_rt_region1_free(r);
    }
    assert_eq!(live_region_bytes(), live);
}

#[test]
fn map_enter_makes_the_maps_region_ambient() {
    let _turn = turn();
    let a = __wolf_rt_region1_new();
    let b = __wolf_rt_region1_new();
    // SAFETY: live regions; the map is a `Map[int, int]` made in `a`.
    unsafe {
        let root = __wolf_rt_region1_enter(a);
        let map = __wolf_rt_map_new(0, 8, 8, 8, 16) as *const c_void;
        __wolf_rt_region_ambient_leave(root);
        let root = __wolf_rt_region1_enter(b);
        let before = (region_bytes(a), region_bytes(b));
        let prev = __wolf_rt_map1_enter(map);
        assert_eq!(prev, b);
        place();
        assert!(region_bytes(a) > before.0);
        assert_eq!(region_bytes(b), before.1);
        __wolf_rt_region_ambient_leave(prev);
        __wolf_rt_region_ambient_leave(root);
        __wolf_rt_region1_free(a);
        __wolf_rt_region1_free(b);
    }
}
