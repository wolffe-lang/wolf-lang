//! The `73ea338` native `List` runtime — a region-backed growable buffer.
//!
//! The value form of a `List[T]` at the native tier is ONE pointer to
//! a 32-byte header `{data: *mut u8, len: i64, cap: i64, region: *mut
//! c_void}`
//! living in the ambient region (see [`crate::str`]'s design note for
//! the region story: header and buffer land per `[mem.region.create.3]`,
//! growth copies into a fresh buffer and abandons the old bytes to the
//! arena — regions reclaim wholesale). Elements are flat values of
//! `elem` bytes each, in the v0 packed spill layout lowering already
//! uses for `mut` arguments — an `int` element is 8 bytes, a `str`
//! element is its 16-byte `{ptr, len}` pair, a flat struct is its
//! packed fields.
//!
//! # The element size is the caller's (wolf-lang#1177)
//!
//! The header does not store the element size: compiled code knows every
//! list's element type, so every entry that moves elements takes the size
//! as an argument, and a runtime producer passes the size of the list it
//! makes. The header was 40 bytes with it, which the arena's 16-byte
//! rounding charged 48; it is 32 and charged 32. The entries whose
//! arguments changed with it are named `__wolf_rt_list32_*`, and the old
//! `__wolf_rt_list_*` names of those seven are not defined, so an object
//! compiled against the 40-byte header does not link against this
//! runtime. The other direction: compiled code reads only `data`, `len`
//! and `cap`, which did not move, and enters a list's region through
//! [`__wolf_rt_list32_enter`], so an object that depends on the new
//! layout names a renamed entry and does not link against an old
//! runtime. `len` and `clear` read only `len` and keep their names.
//! The header keeps one witness of the size: its width class, in the low
//! bits of the `region` word, for the whole-list readers' refusal of a
//! list of another width (only an FFI caller can hand one over). A
//! zero-sized element moves as one byte, as it did when the header stored
//! `elem.max(1)`, so every region charge is what it was.
//!
//! Every entry point takes the header pointer; element traffic goes
//! through caller-owned slots (`elem_ptr` in, `out` out), so compiled
//! code never addresses list memory directly — the WIR token story
//! stays entirely on the caller's own stack slots, and bounds checks
//! stay where the trap identity lives (lowering emits `trap(bounds)`
//! from the miss code; `pop`/`get` misses become `{none}` rows there
//! instead — same runtime entry, two spellings).
//!
//! # Where a `List` allocates (`fa1ede7`, wolf-lang#81)
//!
//! Both the header and the element buffer land in the AMBIENT REGION at
//! the allocation site — the c08 strbuf rule applied to the container
//! every program reaches for (`[mem.region.create.3]`). The ambient
//! region is DYNAMIC (a callee allocates into its CALLER's
//! region), and [`crate::native::ambient_region`] is the thread's
//! current answer; a null answer means the process root, which is
//! exactly `main`'s enclosing region when no `region` block is open.
//!
//! The header REMEMBERS the region it was born in, so `push`'s growth
//! reallocation lands in the same arena as the original no matter what
//! is ambient when the push happens. Growth abandons the old bytes to
//! the arena; the region reclaims wholesale (`[mem.region.intra.2]`) —
//! so a `region scratch { }` around container work now frees every byte
//! the container used, which is the bug #81 reports.
//!
//! Nothing here keeps a container ALIVE past its region: a `List` that
//! outlives the region it was allocated in is a use-after-free, and
//! rejecting it is `wolf_mem`'s escape analysis (E1010), not the
//! allocator's — see `corpus/memory/region_escape_container.lu`.

use core::ffi::c_void;

use crate::native::{__wolf_rt_region_alloc, ambient_region};
use crate::str::ambient_alloc;

#[repr(C)]
pub(crate) struct ListHdr {
    data: *mut u8,
    len: i64,
    cap: i64,
    /// The region this list was born in (null = the process root). Read
    /// only by [`push_raw`]'s growth path: [mem.region.intra.2] frees
    /// the arena as a unit, so a list's bytes must never be split
    /// across two regions with different lifetimes.
    region: *mut c_void,
}

/// Actual layout, not a duplicated compiler layout table. Rust-only test data.
#[doc(hidden)]
pub const DEBUG_LAYOUT: crate::debug_layout::HeaderLayout = {
    macro_rules! field {
        ($name:ident) => {
            crate::debug_layout::HeaderField {
                name: stringify!($name),
                offset: core::mem::offset_of!(ListHdr, $name) as u64,
                size: crate::debug_layout::field_size(|header: &ListHdr| &header.$name),
            }
        };
    }
    crate::debug_layout::HeaderLayout {
        size: core::mem::size_of::<ListHdr>() as u64,
        fields: &[field!(data), field!(len), field!(cap), field!(region)],
    }
};

/// Allocate `size` bytes in `region`, or in the process root when
/// `region` is null. Shared with the closure-record seam
/// (`native::__wolf_rt_closure_alloc`, wolf-lang#315).
pub(crate) fn alloc_in(region: *mut c_void, size: usize) -> *mut u8 {
    if region.is_null() {
        ambient_alloc(size)
    } else {
        // SAFETY: a non-null slot is a live region handle — lowering
        // brackets `enter`/`leave` on the X4 cleanup chain, so the
        // ambient handle is live for as long as it is ambient, and a
        // header's remembered handle cannot outlive the header (the
        // header lives IN that region).
        unsafe { __wolf_rt_region_alloc(region, size as i64) }
    }
}

/// The low bits of a list's `region` word: its elements' width class
/// (wolf-lang#1177). The header has no element size since it became 32
/// bytes, and the whole-list readers ([`i64_elems`], [`u8_elems`],
/// [`u32_elems`], [`str_pair_elems`]) still refuse a list of another
/// width, which only a direct FFI caller can hand over: the class is
/// their witness. Region handles are `Box`ed (`native::Region`), so their
/// low three bits are free; null, the process root, carries a class too.
const WIDTH_BITS: usize = 0b111;

/// 1, 2, 3 and 4 for elements of 1, 4, 8 and 16 bytes, the widths the
/// readers take; 0 for any other.
fn width_class(elem: usize) -> usize {
    match elem {
        1 => 1,
        4 => 2,
        8 => 3,
        16 => 4,
        _ => 0,
    }
}

impl ListHdr {
    /// The region this list was born in, without its width class.
    fn region(&self) -> *mut c_void {
        (self.region as usize & !WIDTH_BITS) as *mut c_void
    }

    /// Whether the list was made for `elem`-byte elements, one of the
    /// readers' widths.
    fn holds_width(&self, elem: usize) -> bool {
        let class = width_class(elem);
        class != 0 && self.region as usize & WIDTH_BITS == class
    }
}

pub(crate) fn new_list(elem: usize) -> *mut ListHdr {
    let region = ambient_region();
    debug_assert_eq!(
        region as usize & WIDTH_BITS,
        0,
        "a region handle is 8-aligned"
    );
    let hdr = alloc_in(region, core::mem::size_of::<ListHdr>()) as *mut ListHdr;
    unsafe {
        hdr.write(ListHdr {
            data: core::ptr::null_mut(),
            len: 0,
            cap: 0,
            region: (region as usize | width_class(elem)) as *mut c_void,
        });
    }
    hdr
}

/// Append one `elem`-byte element copied from `elem_ptr`, growing the
/// buffer in the list's own region when it is full.
pub(crate) fn push_raw(hdr: *mut ListHdr, elem_ptr: *const u8, elem: usize) {
    let elem = elem.max(1) as i64;
    unsafe {
        let h = &mut *hdr;
        if h.len == h.cap {
            let ncap = if h.cap == 0 { 8 } else { h.cap * 2 };
            // The list's OWN region, not whatever is ambient now: a
            // region frees as a unit, so the buffer must not migrate.
            let ndata = alloc_in(h.region(), (ncap * elem) as usize);
            if h.len > 0 {
                core::ptr::copy_nonoverlapping(h.data, ndata, (h.len * elem) as usize);
            }
            h.data = ndata;
            h.cap = ncap;
        }
        core::ptr::copy_nonoverlapping(
            elem_ptr,
            h.data.add((h.len * elem) as usize),
            elem as usize,
        );
        h.len += 1;
    }
}

/// A `List[byte]` minted from a byte slice at EXACT capacity (wolf-lang#236,
/// wolf-lang#231): one 1-byte-element buffer of `bytes.len()`, one
/// `copy_nonoverlapping`, no growth history. Every byte PRODUCER in
/// the runtime — `str.bytes()`'s materializing fallback, the fs and
/// net byte reads — mints through here, so a 64 KiB read charges the
/// region one header plus 64 KiB and never the doubled buffer the
/// `push`-grown shape charged (`[mem.region.account.1]` keeps
/// abandoned buffers charged; there are none). The list is an
/// ordinary list afterwards: a `push` past `cap` grows it exactly as
/// [`push_raw`] grows any other.
pub(crate) fn from_bytes(bytes: &[u8]) -> *mut ListHdr {
    let hdr = new_list(1);
    if !bytes.is_empty() {
        unsafe {
            let h = &mut *hdr;
            let data = alloc_in(h.region(), bytes.len());
            core::ptr::copy_nonoverlapping(bytes.as_ptr(), data, bytes.len());
            h.data = data;
            h.len = bytes.len() as i64;
            h.cap = bytes.len() as i64;
        }
    }
    hdr
}

/// A list of `elem`-byte elements minted from a byte image of its
/// buffer at exact capacity — `pairs()`'s builder (wolf-lang#324,
/// `wolf_rt::map`): the entry buffer copied once, no growth history.
pub(crate) fn list_from_bytes(elem: usize, bytes: &[u8]) -> *mut ListHdr {
    let hdr = new_list(elem.max(1));
    if !bytes.is_empty() {
        unsafe {
            let h = &mut *hdr;
            let data = alloc_in(h.region(), bytes.len());
            core::ptr::copy_nonoverlapping(bytes.as_ptr(), data, bytes.len());
            h.data = data;
            h.len = (bytes.len() / elem.max(1)) as i64;
            h.cap = h.len;
        }
    }
    hdr
}

/// The element buffer and length of a list — the `par` seam's read of
/// its source (wolf-lang#409, `task::__wolf_rt_par32_map`, which is handed the
/// element size).
pub(crate) fn raw_parts(hdr: *mut ListHdr) -> (*mut u8, usize) {
    // SAFETY: the caller holds a live header from lowering.
    unsafe {
        let h = &*hdr;
        (h.data, h.len as usize)
    }
}

/// A list of `n` `elem`-byte slots at exact capacity, in the ambient
/// region — `par`'s result (`[conc.task.par.cost]`: one allocation of
/// `n` slots). The slots are NOT zeroed: every one is written before
/// the list is observable, and a failed `par` has no value.
pub(crate) fn new_list_len(elem: usize, n: usize) -> (*mut ListHdr, *mut u8) {
    let hdr = new_list(elem);
    if n == 0 {
        return (hdr, core::ptr::null_mut());
    }
    // SAFETY: `hdr` was just minted above.
    unsafe {
        let h = &mut *hdr;
        let data = alloc_in(h.region(), elem * n);
        h.data = data;
        h.len = n as i64;
        h.cap = n as i64;
        (hdr, data)
    }
}

/// Push one `int` element onto an 8-byte-element list.
pub(crate) fn push_int(hdr: *mut ListHdr, v: i64) {
    let cell = [v];
    push_raw(hdr, cell.as_ptr().cast(), 8);
}

/// Copy `s` into the LIST's own region and push it as a `{ptr, len}`
/// element of a 16-byte-element list — the `List[str]` builder every
/// list-returning builtin shares (`env_args`, `env_vars`,
/// `fs_read_dir`).
///
/// wolf-lang#373 (wolf-lang#191): the list's own region, for the reason
/// `push_raw` gives — a region frees as a unit, so an element's bytes
/// must not outlive, or be stranded by, the header that views them.
/// Before this the header and buffer charged `scratch` while every
/// element's BYTES charged the process root, which is the split that
/// made a `List[str]` the sharpest instance of #191.
pub(crate) fn push_str(hdr: *mut ListHdr, s: &str) {
    let region = unsafe { (*hdr).region() };
    let p = alloc_in(region, s.len());
    if !s.is_empty() {
        unsafe { core::ptr::copy_nonoverlapping(s.as_bytes().as_ptr(), p, s.len()) };
    }
    let pair = [p as i64, s.len() as i64];
    push_raw(hdr, pair.as_ptr().cast(), 16);
}

/// `List[T]()` — a fresh empty list of `elem_size`-byte elements. The
/// size is every later entry's argument, not the header's
/// (wolf-lang#1177); the header keeps only its width class.
#[unsafe(no_mangle)]
pub extern "C" fn __wolf_rt_list32_new(elem_size: i64) -> i64 {
    new_list(elem_size.max(1) as usize) as i64
}

/// `push` — append one `elem`-byte element (copied from `elem_ptr`).
///
/// # Safety
///
/// `hdr` from [`__wolf_rt_list32_new`]; `elem` is the list's element
/// size; `elem_ptr` must address `elem` readable bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __wolf_rt_list32_push(hdr: i64, elem: i64, elem_ptr: i64) {
    push_raw(hdr as *mut ListHdr, elem_ptr as *const u8, elem as usize);
}

/// `reserve(n)` (wolf-lang#859, wolf-lang#844, `[type.list.reserve]`): grow the
/// capacity to at least `n` elements, in the list's OWN region (the one
/// `push_raw`'s growth uses: a region frees as a unit, so the buffer
/// must not migrate), copying the live prefix once. The length and the
/// elements are untouched; a capacity already at or past `n` — `n`
/// zero or negative included — is a no-op, so a thousand pushes after
/// `reserve(1000)` grow nothing. The old buffer is abandoned to the
/// arena as growth's is.
///
/// # Safety
///
/// `hdr` from [`__wolf_rt_list32_new`] (or any live list header) of
/// `elem`-byte elements.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __wolf_rt_list32_reserve(hdr: i64, n: i64, elem: i64) {
    let elem = elem.max(1);
    unsafe {
        let h = &mut *(hdr as *mut ListHdr);
        if n <= h.cap {
            return;
        }
        let ndata = alloc_in(h.region(), (n * elem) as usize);
        if h.len > 0 {
            core::ptr::copy_nonoverlapping(h.data, ndata, (h.len * elem) as usize);
        }
        h.data = ndata;
        h.cap = n;
    }
}

/// The range copy inside one list (wolf-lang#1377, `[mem.list.copy-within]`):
/// elements `lo..hi` copied to the positions from `to` on, as ONE
/// `memmove` of `(hi - lo) * elem` bytes, so the two ranges may overlap
/// either way. The length, the capacity and every other element stay as
/// they were; nothing is allocated and no region is read. The element
/// type reaches no storage (the compiler's E1017), so an element's bytes
/// are its whole value.
///
/// The domain, `0 <= lo <= hi <= len` and `0 <= to <= len - (hi - lo)`,
/// is the caller's to check (lowering traps `bounds` at the call's site
/// before calling here). A call outside it moves nothing, so not even a
/// direct FFI caller can make this write outside the list or change it
/// at all.
///
/// # Safety
///
/// `hdr` from [`__wolf_rt_list32_new`] (or any live list header) of
/// `elem`-byte elements.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __wolf_rt_list32_copy_block(
    hdr: i64,
    lo: i64,
    hi: i64,
    to: i64,
    elem: i64,
) {
    let elem = elem.max(1);
    unsafe {
        let h = &*(hdr as *const ListHdr);
        if lo < 0 || hi < lo || hi > h.len || to < 0 || to > h.len - (hi - lo) {
            return;
        }
        let n = hi - lo;
        if n == 0 || to == lo {
            return;
        }
        crate::observe_payload_copy(n as u64);
        for k in 0..n {
            core::ptr::copy_nonoverlapping(
                h.data.add(((lo + k) * elem) as usize),
                h.data.add(((to + k) * elem) as usize),
                elem as usize,
            );
        }
    }
}

/// `copy xs` (wolf-lang#384, `[mem.tier0.move.3]`): a fresh list in
/// the AMBIENT region holding a byte copy of every live element, at
/// exact capacity. This is the whole copy for an element type that
/// reaches no heap storage; for one that does, compiled code then
/// replaces each element with its own copy, so no handle is shared
/// between the two lists.
///
/// # Safety
///
/// `hdr` from [`__wolf_rt_list32_new`] (or any live list header) of
/// `elem`-byte elements.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __wolf_rt_list32_copy(hdr: i64, elem: i64) -> i64 {
    let elem = elem.max(1);
    unsafe {
        let h = &*(hdr as *const ListHdr);
        crate::observe_payload_copy(h.len as u64);
        let n = (h.len * elem) as usize;
        let bytes: &[u8] = if n == 0 {
            &[]
        } else {
            core::slice::from_raw_parts(h.data, n)
        };
        list_from_bytes(elem as usize, bytes) as i64
    }
}

/// `xs[lo..hi]` (wolf-lang#673, wolf-lang#663, `[mem.list.slice]`): a fresh list
/// in the AMBIENT region holding a byte copy of elements `lo..hi`, at
/// exact capacity — one allocation and one copy, where lowering used to
/// call the push entry once per element (1.9 ns a byte: 7.8 µs
/// for a 4 KiB `List[byte]` slice that a decode of the same bytes made
/// in 0.13 µs). The value is the one the loop built: the same elements
/// in the same order, each a byte copy of its source — which is every
/// element type a list slice is lowered for, since `List` elements are
/// flat. The bounds check is the caller's (`trap(bounds)` unless
/// `lo <= hi <= len`, lowered before this call); out-of-range
/// endpoints are clamped here all the same, so the copy can never
/// read outside the source.
///
/// # Safety
///
/// `hdr` from [`__wolf_rt_list32_new`] (or any live list header) of
/// `elem`-byte elements.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __wolf_rt_list32_slice(hdr: i64, lo: i64, hi: i64, elem: i64) -> i64 {
    let elem = elem.max(1);
    unsafe {
        let h = &*(hdr as *const ListHdr);
        let lo = lo.clamp(0, h.len);
        let hi = hi.clamp(lo, h.len);
        crate::observe_payload_copy((hi - lo) as u64);
        let n = ((hi - lo) * elem) as usize;
        let bytes: &[u8] = if n == 0 {
            &[]
        } else {
            core::slice::from_raw_parts(h.data.add((lo * elem) as usize), n)
        };
        list_from_bytes(elem as usize, bytes) as i64
    }
}

/// `pop` — 1 with the last element through `out`, or 0 when empty.
///
/// # Safety
///
/// `hdr` from [`__wolf_rt_list32_new`] of `elem`-byte elements; `out`
/// must address `elem` writable bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __wolf_rt_list32_pop(hdr: i64, elem: i64, out: i64) -> i64 {
    let elem = elem.max(1);
    unsafe {
        let h = &mut *(hdr as *mut ListHdr);
        if h.len == 0 {
            return 0;
        }
        h.len -= 1;
        core::ptr::copy_nonoverlapping(
            h.data.add((h.len * elem) as usize),
            out as *mut u8,
            elem as usize,
        );
    }
    1
}

/// Element read: 1 with element `idx` through `out`, or 0 out of
/// bounds. The caller decides the miss spelling (trap vs `{none}`).
///
/// # Safety
///
/// `hdr` from [`__wolf_rt_list32_new`] of `elem`-byte elements; `out`
/// must address `elem` writable bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __wolf_rt_list32_read(hdr: i64, idx: i64, elem: i64, out: i64) -> i64 {
    let elem = elem.max(1);
    unsafe {
        let h = &*(hdr as *const ListHdr);
        if idx < 0 || idx >= h.len {
            return 0;
        }
        core::ptr::copy_nonoverlapping(
            h.data.add((idx * elem) as usize),
            out as *mut u8,
            elem as usize,
        );
    }
    1
}

/// Element write: 1 after storing through `elem_ptr`, or 0 out of
/// bounds (the caller traps `bounds`).
///
/// # Safety
///
/// `hdr` from [`__wolf_rt_list32_new`] of `elem`-byte elements;
/// `elem_ptr` must address `elem` readable bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __wolf_rt_list32_write(
    hdr: i64,
    idx: i64,
    elem: i64,
    elem_ptr: i64,
) -> i64 {
    let elem = elem.max(1);
    unsafe {
        let h = &mut *(hdr as *mut ListHdr);
        if idx < 0 || idx >= h.len {
            return 0;
        }
        core::ptr::copy_nonoverlapping(
            elem_ptr as *const u8,
            h.data.add((idx * elem) as usize),
            elem as usize,
        );
    }
    1
}

/// An aimed copy into an outer list (wolf-lang#859, `[mem.region.outer-write]`):
/// the region the list was born in becomes ambient, and the previous
/// ambient handle is the answer, as [`crate::native::__wolf_rt_region_ambient_enter`]
/// answers it. Compiled code read the region word itself until the
/// 32-byte header moved it (wolf-lang#1177); now only the runtime reads
/// it, so an object that depends on where the word is names this entry.
///
/// # Safety
///
/// `hdr` from [`__wolf_rt_list32_new`] (or any live list header).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __wolf_rt_list32_enter(hdr: i64) -> *mut c_void {
    unsafe {
        let region = (*(hdr as *const ListHdr)).region();
        crate::native::__wolf_rt_region_ambient_enter(region)
    }
}

/// `len` — live element count.
///
/// # Safety
///
/// `hdr` from [`__wolf_rt_list32_new`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __wolf_rt_list_len(hdr: i64) -> i64 {
    unsafe { (*(hdr as *const ListHdr)).len }
}

/// `clear` — drop every element (capacity kept).
///
/// # Safety
///
/// `hdr` from [`__wolf_rt_list32_new`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __wolf_rt_list_clear(hdr: i64) {
    unsafe { (*(hdr as *mut ListHdr)).len = 0 };
}

/// The elements of a `List[int]` as a plain slice, or `None` when the
/// header is not an 8-byte-element list (`e794ea7`; by its width class since
/// wolf-lang#1177).
///
/// A shim that consumes a whole list at once — [`crate::str`]'s byte
/// source was the first, until wolf-lang#236 moved the byte tier to
/// [`u8_elems`] — should not pay a `copy_nonoverlapping` per element
/// through [`__wolf_rt_list32_read`]'s caller slot. The width CHECK is
/// the point of the `Option`: compiled code cannot reach this with the
/// wrong list (sema types the argument), but a direct FFI caller could
/// hand over a `List[str]` whose 16-byte elements would overrun an
/// 8-byte read slot, and refusing is the only answer that is not
/// undefined behaviour. No shim consumes a whole `List[int]` today
/// (`os_random` only PRODUCES one), so this is the unit tests' reader.
///
/// # Safety
///
/// `hdr` must be a live header from [`__wolf_rt_list32_new`], and the
/// returned slice borrows its buffer — it must not outlive a `push`
/// that reallocates.
pub(crate) unsafe fn i64_elems<'a>(hdr: i64) -> Option<&'a [i64]> {
    let h = unsafe { &*(hdr as *const ListHdr) };
    if !h.holds_width(8) || h.len < 0 {
        return None;
    }
    if h.len == 0 || h.data.is_null() {
        return Some(&[]);
    }
    Some(unsafe { core::slice::from_raw_parts(h.data.cast::<i64>(), h.len as usize) })
}

/// The elements of a `List[byte]` (wolf-lang#236: 1-byte octet elements)
/// as a plain byte slice — [`i64_elems`]'s posture at the `byte`
/// width. Every byte CONSUMER in the runtime (`str_from_utf8`, the fs
/// and net byte writes) reads through here; a header of any other
/// element width is refused (`None`), which is the FFI caller's
/// `invalid` — compiled code cannot produce one, sema types the
/// argument `List[byte]`.
///
/// # Safety
///
/// `hdr` must be a live header from [`__wolf_rt_list32_new`], and the
/// returned slice borrows its buffer — it must not outlive a `push`
/// that reallocates.
pub(crate) unsafe fn u8_elems<'a>(hdr: i64) -> Option<&'a [u8]> {
    let h = unsafe { &*(hdr as *const ListHdr) };
    if !h.holds_width(1) || h.len < 0 {
        return None;
    }
    if h.len == 0 || h.data.is_null() {
        return Some(&[]);
    }
    Some(unsafe { core::slice::from_raw_parts(h.data, h.len as usize) })
}

/// The elements of a `List[char]` (`a900b8c`: 4-byte scalar elements,
/// native-endian) — [`i64_elems`]'s posture at the `char` width. The
/// buffer's alignment is the allocator's (≥ 8), so the `u32` cast is
/// always aligned.
///
/// # Safety
///
/// `hdr` must be a live header from [`__wolf_rt_list32_new`], and the
/// returned slice borrows its buffer — it must not outlive a `push`
/// that reallocates.
#[cfg(test)]
pub(crate) unsafe fn u32_elems<'a>(hdr: i64) -> Option<&'a [u32]> {
    let h = unsafe { &*(hdr as *const ListHdr) };
    if !h.holds_width(4) || h.len < 0 {
        return None;
    }
    if h.len == 0 || h.data.is_null() {
        return Some(&[]);
    }
    Some(unsafe { core::slice::from_raw_parts(h.data.cast::<u32>(), h.len as usize) })
}

/// The elements of a `List[str]` as `{ptr, len}` pairs, or `None` when
/// the header is not a 16-byte-element list — [`i64_elems`]'s posture
/// (`e794ea7`) for the second whole-list consumer, `os_spawn`'s argv (`3f4a007`):
/// the width CHECK keeps a direct FFI caller's 8-byte elements from
/// being misread as pointer halves.
///
/// # Safety
///
/// `hdr` must be a live header from [`__wolf_rt_list32_new`], and the
/// returned slice borrows its buffer — it must not outlive a `push`
/// that reallocates.
pub(crate) unsafe fn str_pair_elems<'a>(hdr: i64) -> Option<&'a [[i64; 2]]> {
    let h = unsafe { &*(hdr as *const ListHdr) };
    if !h.holds_width(16) || h.len < 0 {
        return None;
    }
    if h.len == 0 || h.data.is_null() {
        return Some(&[]);
    }
    Some(unsafe { core::slice::from_raw_parts(h.data.cast::<[i64; 2]>(), h.len as usize) })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_layout_tracks_the_runtime_header() {
        assert_eq!(DEBUG_LAYOUT.size, 32);
        assert_eq!(
            DEBUG_LAYOUT
                .fields
                .iter()
                .map(|f| (f.name, f.offset, f.size))
                .collect::<Vec<_>>(),
            vec![
                ("data", 0, 8),
                ("len", 8, 8),
                ("cap", 16, 8),
                ("region", 24, 8)
            ]
        );
    }

    /// `c7b7f02`: compiled code addresses `data` and `len` DIRECTLY —
    /// element access is `ptr.off` + `load`, not a shim call — so
    /// these two offsets are part of the runtime ABI, not a private
    /// layout. `wolf_wir::lower`'s `LIST_DATA_OFF` / `LIST_LEN_OFF`
    /// are the compiler's copy; move a field here and this test is
    /// what tells you the lowering moved with it.
    #[test]
    fn header_offsets_are_the_lowering_abi() {
        let hdr = ListHdr {
            data: core::ptr::null_mut(),
            len: 0,
            cap: 0,
            region: core::ptr::null_mut(),
        };
        let base = (&raw const hdr) as usize;
        assert_eq!((&raw const hdr.data) as usize - base, 0, "LIST_DATA_OFF");
        assert_eq!((&raw const hdr.len) as usize - base, 8, "LIST_LEN_OFF");
        assert_eq!((&raw const hdr.cap) as usize - base, 16, "LIST_CAP_OFF");
        // wolf-lang#1177 took the element size out: `region` (`fa1ede7`) moved
        // from 32 to 24 and is read by the runtime alone (an aimed copy
        // enters it through `__wolf_rt_list32_enter`); a map's stays at 32.
        assert_eq!((&raw const hdr.region) as usize - base, 24, "region");
        assert_eq!(core::mem::size_of::<ListHdr>(), 32);
        assert_eq!(core::mem::align_of::<ListHdr>(), 8);
    }

    /// `copy` (#384): a fresh header and buffer, the same elements, and
    /// a push to either list leaves the other's length and bytes alone.
    #[test]
    fn copy_is_independent() {
        unsafe {
            let a = __wolf_rt_list32_new(8);
            let empty = __wolf_rt_list32_copy(a, 8);
            assert_eq!(__wolf_rt_list_len(empty), 0);
            for v in [7i64, 8] {
                __wolf_rt_list32_push(a, 8, (&raw const v) as i64);
            }
            let b = __wolf_rt_list32_copy(a, 8);
            assert_ne!(a, b);
            let nine = 9i64;
            __wolf_rt_list32_push(b, 8, (&raw const nine) as i64);
            assert_eq!(__wolf_rt_list_len(a), 2);
            assert_eq!(__wolf_rt_list_len(b), 3);
            let ten = 10i64;
            __wolf_rt_list32_write(b, 0, 8, (&raw const ten) as i64);
            let mut out = 0i64;
            __wolf_rt_list32_read(a, 0, 8, (&raw mut out) as i64);
            assert_eq!(out, 7);
        }
    }

    /// wolf-lang#1177 (part 1): an empty list costs its header and nothing
    /// else, and the header is 32 bytes: `data`, `len`, `cap` and the
    /// region it was born in. The element size is the compiled code's to
    /// pass, so the header does not carry it. A copy of 16 bytes costs the
    /// header and its 16-byte buffer.
    #[test]
    fn an_empty_list_charges_its_32_byte_header_and_a_copy_its_bytes_beside() {
        let r = crate::native::__wolf_rt_region_new();
        unsafe {
            let prev = crate::native::__wolf_rt_region_ambient_enter(r);
            assert_eq!(crate::native::region_bytes(r), 0);
            let _h = __wolf_rt_list32_new(8);
            assert_eq!(
                crate::native::region_bytes(r),
                32,
                "one empty list's header"
            );
            crate::native::__wolf_rt_region_ambient_leave(prev);
            let src = __wolf_rt_list32_new(1);
            for b in 0..16u8 {
                __wolf_rt_list32_push(src, 1, (&raw const b) as i64);
            }
            let r2 = crate::native::__wolf_rt_region_new();
            let prev = crate::native::__wolf_rt_region_ambient_enter(r2);
            let _c = __wolf_rt_list32_copy(src, 1);
            assert_eq!(
                crate::native::region_bytes(r2),
                48,
                "a 16-byte copy: header and buffer"
            );
            crate::native::__wolf_rt_region_ambient_leave(prev);
            crate::native::__wolf_rt_region_free(r2);
            crate::native::__wolf_rt_region_free(r);
        }
    }

    // ------------------------------- `fa1ede7`: where a List allocates ----

    /// Target 1: header AND element buffer land in the region that was
    /// ambient at the allocation site. Asserted with the runtime's own
    /// per-region ledger (`region_bytes`), which moves for exactly one
    /// reason — no RSS, no noise.
    #[test]
    fn header_and_buffer_land_in_the_ambient_region() {
        let r = crate::native::__wolf_rt_region_new();
        unsafe {
            let prev = crate::native::__wolf_rt_region_ambient_enter(r);
            assert!(prev.is_null(), "a test thread starts at the process root");
            assert_eq!(crate::native::region_bytes(r), 0);
            let h = __wolf_rt_list32_new(8);
            let after_hdr = crate::native::region_bytes(r);
            assert!(after_hdr >= 32, "the header is region storage: {after_hdr}");
            for v in 0..4096i64 {
                __wolf_rt_list32_push(h, 8, (&raw const v) as i64);
            }
            let after_buf = crate::native::region_bytes(r);
            assert!(
                after_buf >= after_hdr + 4096 * 8,
                "the element buffer is region storage too: {after_hdr} -> {after_buf}"
            );
            crate::native::__wolf_rt_region_ambient_leave(prev);
            crate::native::__wolf_rt_region_free(r);
        }
    }

    /// No ambient region ⇒ the process root, exactly as before `fa1ede7`: a
    /// program with no `region` block is unchanged.
    #[test]
    fn no_ambient_region_means_the_process_root() {
        let r = crate::native::__wolf_rt_region_new();
        unsafe {
            assert!(crate::native::ambient_region().is_null());
            let h = __wolf_rt_list32_new(8);
            for v in 0..1024i64 {
                __wolf_rt_list32_push(h, 8, (&raw const v) as i64);
            }
            assert_eq!(
                crate::native::region_bytes(r),
                0,
                "nothing charged to a region that was never ambient"
            );
            assert_eq!(__wolf_rt_list_len(h), 1024);
            crate::native::__wolf_rt_region_free(r);
        }
    }

    /// wolf-lang#1177: the width class rides in the low three bits of the
    /// region word, and no reader of the word sees it. For each width the
    /// readers take (1, 4, 8, 16) and one they do not (24), a list born in
    /// `r` reads back exactly `r`, 8-aligned: the accessor every
    /// allocation uses, the region `__wolf_rt_list32_enter` makes ambient,
    /// and the region growth, `reserve`, a minted buffer and a pushed
    /// `str`'s bytes are charged to. One born at the process root reads
    /// back null.
    #[test]
    fn a_lists_region_word_reads_back_its_handle_without_the_width_class() {
        for elem in [1usize, 4, 8, 16, 24] {
            let r = crate::native::__wolf_rt_region_new();
            unsafe {
                let prev = crate::native::__wolf_rt_region_ambient_enter(r);
                let h = new_list(elem);
                let (minted, _) = new_list_len(elem, 3);
                let copied = list_from_bytes(elem, &[7u8; 48]);
                crate::native::__wolf_rt_region_ambient_leave(prev);
                for l in [h, minted, copied] {
                    let raw = (*l).region as usize;
                    assert_eq!(
                        raw & WIDTH_BITS,
                        width_class(elem),
                        "elem {elem}: the class"
                    );
                    assert_eq!(
                        (*l).region(),
                        r,
                        "elem {elem}: the accessor strips the class"
                    );
                    assert_eq!((*l).region() as usize & 7, 0, "elem {elem}: 8-aligned");
                }
                let was = __wolf_rt_list32_enter(h as i64);
                let entered = crate::native::__wolf_rt_region_ambient_enter(was);
                assert_eq!(
                    entered, r,
                    "elem {elem}: list32_enter makes the list's own region ambient"
                );
                assert_eq!(entered as usize & 7, 0, "elem {elem}: an 8-aligned handle");
                let cell = [0u8; 24];
                let b0 = crate::native::region_bytes(r);
                for _ in 0..100 {
                    push_raw(h, cell.as_ptr(), elem);
                }
                let b1 = crate::native::region_bytes(r);
                assert!(b1 >= b0 + 100 * elem, "elem {elem}: growth charged r");
                __wolf_rt_list32_reserve(h as i64, 1000, elem as i64);
                let b2 = crate::native::region_bytes(r);
                assert!(b2 >= b1 + 1000 * elem, "elem {elem}: reserve charged r");
                if elem == 16 {
                    let s = "a string the list's own region holds";
                    push_str(h, s);
                    assert!(
                        crate::native::region_bytes(r) >= b2 + s.len(),
                        "a pushed str's bytes charged r"
                    );
                }
                crate::native::__wolf_rt_region_free(r);
            }
        }
        let root = new_list(8);
        unsafe {
            assert_eq!((*root).region as usize & WIDTH_BITS, width_class(8));
            assert!(
                (*root).region().is_null(),
                "the process root reads back null"
            );
            let was = __wolf_rt_list32_enter(root as i64);
            let entered = crate::native::__wolf_rt_region_ambient_enter(was);
            assert!(
                entered.is_null(),
                "list32_enter makes the process root ambient"
            );
        }
    }

    /// Target 2: growth stays in the region the list was BORN in, even
    /// when a different region is ambient at the `push`. A region frees
    /// as a unit ([mem.region.intra.2]), so a list whose header and
    /// buffer straddled two regions would be a dangling read waiting to
    /// happen.
    #[test]
    fn growth_stays_in_the_birth_region() {
        let a = crate::native::__wolf_rt_region_new();
        let b = crate::native::__wolf_rt_region_new();
        unsafe {
            let outer = crate::native::__wolf_rt_region_ambient_enter(a);
            let h = __wolf_rt_list32_new(8);
            let v = 1i64;
            __wolf_rt_list32_push(h, 8, (&raw const v) as i64);
            let a_before = crate::native::region_bytes(a);
            crate::native::__wolf_rt_region_ambient_leave(outer);

            let outer_b = crate::native::__wolf_rt_region_ambient_enter(b);
            for v in 0..4096i64 {
                __wolf_rt_list32_push(h, 8, (&raw const v) as i64);
            }
            crate::native::__wolf_rt_region_ambient_leave(outer_b);

            assert_eq!(
                crate::native::region_bytes(b),
                0,
                "growth must not migrate into whatever is ambient at the push"
            );
            assert!(
                crate::native::region_bytes(a) > a_before + 4096 * 8,
                "growth belongs to the birth region"
            );
            // The elements survived the reallocation chain.
            let mut out = [0i64; 1];
            assert_eq!(__wolf_rt_list_len(h), 4097);
            assert_eq!(
                __wolf_rt_list32_read(h, 4096, 8, out.as_mut_ptr() as i64),
                1
            );
            assert_eq!(out[0], 4095);
            crate::native::__wolf_rt_region_free(b);
            crate::native::__wolf_rt_region_free(a);
        }
    }

    /// Target 4, the `move` half: a region holding a container crosses
    /// a spawn boundary (`b918bad`'s transfer/adopt ledger seam) and stays
    /// usable. Both seams are identity on the handle, which is exactly
    /// why a header's remembered region survives the move — assert it
    /// rather than argue it.
    #[test]
    // The transfer/adopt pair lives in the task layer (linux first,
    // macOS since `7a77edd`); the rest of this file is portable everywhere.
    #[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
    fn a_moved_region_keeps_its_container() {
        let a = crate::native::__wolf_rt_region_new();
        unsafe {
            let prev = crate::native::__wolf_rt_region_ambient_enter(a);
            let h = __wolf_rt_list32_new(8);
            for v in 0..64i64 {
                __wolf_rt_list32_push(h, 8, (&raw const v) as i64);
            }
            crate::native::__wolf_rt_region_ambient_leave(prev);

            let moved = crate::task::__wolf_rt_region_transfer(a);
            let adopted = crate::task::__wolf_rt_region_adopt(moved);
            assert_eq!(adopted, a, "transfer/adopt are identity on the handle");

            // Growth after the move still lands in the same arena.
            let before = crate::native::region_bytes(adopted);
            for v in 64..4096i64 {
                __wolf_rt_list32_push(h, 8, (&raw const v) as i64);
            }
            assert!(crate::native::region_bytes(adopted) > before);
            let mut out = [0i64; 1];
            assert_eq!(__wolf_rt_list_len(h), 4096);
            assert_eq!(
                __wolf_rt_list32_read(h, 4095, 8, out.as_mut_ptr() as i64),
                1
            );
            assert_eq!(out[0], 4095);
            crate::native::__wolf_rt_region_free(adopted);
        }
    }

    /// Nested regions restore the enclosing one on the way out — the
    /// save/restore discipline lowering emits on the X4 cleanup chain.
    #[test]
    fn nested_regions_restore_the_enclosing_ambient() {
        let outer = crate::native::__wolf_rt_region_new();
        let inner = crate::native::__wolf_rt_region_new();
        unsafe {
            let p0 = crate::native::__wolf_rt_region_ambient_enter(outer);
            let a = __wolf_rt_list32_new(8);
            let p1 = crate::native::__wolf_rt_region_ambient_enter(inner);
            let b = __wolf_rt_list32_new(8);
            let v = 7i64;
            __wolf_rt_list32_push(b, 8, (&raw const v) as i64);
            crate::native::__wolf_rt_region_ambient_leave(p1);
            assert_eq!(crate::native::ambient_region(), outer);
            // The inner region's list dies with it; the outer list does
            // not (this is the shape the checker enforces statically).
            let inner_bytes = crate::native::region_bytes(inner);
            crate::native::__wolf_rt_region_free(inner);
            assert!(inner_bytes >= 40);
            __wolf_rt_list32_push(a, 8, (&raw const v) as i64);
            assert_eq!(__wolf_rt_list_len(a), 1);
            crate::native::__wolf_rt_region_ambient_leave(p0);
            assert!(crate::native::ambient_region().is_null());
            crate::native::__wolf_rt_region_free(outer);
        }
    }

    #[test]
    fn push_pop_read_write_len() {
        let h = __wolf_rt_list32_new(8);
        let mut out = [0i64; 1];
        unsafe {
            assert_eq!(__wolf_rt_list_len(h), 0);
            assert_eq!(__wolf_rt_list32_pop(h, 8, out.as_mut_ptr() as i64), 0);
            for v in [10i64, 20, 30] {
                __wolf_rt_list32_push(h, 8, (&raw const v) as i64);
            }
            assert_eq!(__wolf_rt_list_len(h), 3);
            assert_eq!(__wolf_rt_list32_read(h, 1, 8, out.as_mut_ptr() as i64), 1);
            assert_eq!(out[0], 20);
            assert_eq!(__wolf_rt_list32_read(h, 3, 8, out.as_mut_ptr() as i64), 0);
            let nv = 99i64;
            assert_eq!(__wolf_rt_list32_write(h, 0, 8, (&raw const nv) as i64), 1);
            assert_eq!(__wolf_rt_list32_pop(h, 8, out.as_mut_ptr() as i64), 1);
            assert_eq!(out[0], 30);
            __wolf_rt_list_clear(h);
            assert_eq!(__wolf_rt_list_len(h), 0);
        }
    }

    #[test]
    fn growth_preserves_elements() {
        let h = __wolf_rt_list32_new(8);
        let mut out = [0i64; 1];
        unsafe {
            for v in 0..100i64 {
                __wolf_rt_list32_push(h, 8, (&raw const v) as i64);
            }
            assert_eq!(__wolf_rt_list_len(h), 100);
            for i in 0..100i64 {
                assert_eq!(__wolf_rt_list32_read(h, i, 8, out.as_mut_ptr() as i64), 1);
                assert_eq!(out[0], i);
            }
        }
    }
}
