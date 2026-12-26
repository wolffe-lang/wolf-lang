//! `[abi.native.region]` (spec/04-abi.md): the region entries published for
//! a second implementation, under the contracts `region1` and `map1`.
//!
//! Like the `host1` entries ([`crate::published`]), these are thin wrappers
//! over the internal entries the compiler's own lowering calls, so the
//! internal shapes can change while these keep theirs. The entry that ends
//! an enter, [`crate::native::__wolf_rt_region_ambient_leave`], is published
//! under its own name.
//!
//! A change to what one of these does is a new contract under a new name
//! (`region2`, `map2`), never an edit here (`[abi.native.unstable]`).

use core::ffi::c_void;

use crate::native::{__wolf_rt_region_ambient_enter, __wolf_rt_region_free, __wolf_rt_region_new};

/// `[abi.native.region.new]`: a fresh, empty region without a cap. The
/// ambient region does not change.
#[unsafe(no_mangle)]
pub extern "C" fn __wolf_rt_region1_new() -> *mut c_void {
    let region = __wolf_rt_region_new();
    unsafe { crate::native::__wolf_rt_region_alloc(region, 16) };
    region
}

/// `[abi.native.region.enter]`: make `region` ambient on this thread (null
/// is the process root) and answer the region that was.
///
/// # Safety
///
/// `region` is null or a live region, live until the matching
/// [`crate::native::__wolf_rt_region_ambient_leave`] has returned.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __wolf_rt_region1_enter(region: *mut c_void) -> *mut c_void {
    // SAFETY: the caller's contract is the internal entry's.
    unsafe { __wolf_rt_region_ambient_enter(region) }
}

/// `[abi.native.region.free]`: free `region` and everything placed in it.
///
/// # Safety
///
/// `region` is a live region, ambient on no thread and restored by no later
/// leave; the handle and every address in the region are dead afterwards.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __wolf_rt_region1_free(region: *mut c_void) {
    // SAFETY: the caller's contract is the internal entry's.
    unsafe { __wolf_rt_region_free(region) }
}

/// `[abi.native.region.map_enter]`: make the map's own region ambient and
/// answer the region that was, as `__wolf_rt_list32_enter` does for a list.
///
/// # Safety
///
/// `map` is a live map this runtime made, and its region is live until the
/// matching [`crate::native::__wolf_rt_region_ambient_leave`] has returned.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __wolf_rt_map1_enter(map: *const c_void) -> *mut c_void {
    // SAFETY: a live map's header, whose region is live or null.
    unsafe { __wolf_rt_region_ambient_enter(crate::map::birth_region(map)) }
}
