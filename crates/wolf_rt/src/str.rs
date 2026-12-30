//! The `73ea338` native `str` runtime — region-backed strbuf materialization.
//!
//! # Design note: region-backed strbuf materialization (owed by c08)
//!
//! A materialized `str` is an allocation like any other, and it lands
//! in the **ambient region** per `[mem.region.create.3]` — I15's
//! `#[noalloc]` law makes the allocation story a decision, not a
//! shortcut, so this note records the decision:
//!
//! - **The value form is unchanged.** A `str` stays the two-word
//!   `{ptr, len}` pair (`0a68e8c`); materialization only decides where the
//!   BYTES live. Literals stay in rodata; zero-copy results (`trim`,
//!   `get`, `strip_*`, `split` elements) stay subslices of their
//!   receiver's bytes; only genuinely new byte sequences (interpolation,
//!   `upper`/`lower`, `repeat`, `replace`, `fs_read_text`) allocate.
//! - **The ambient region, realized.** The checked lane tracks an
//!   ambient-region stack and charges every materialization against
//!   it. So does the native tier, since wolf-lang#373 (wolf-lang#191):
//!   [`write_owned`] — the one function every materializing shim in
//!   this file funnels through — routes through `list::alloc_in`, the
//!   same dispatch `List` has used since s76/#81, so the bytes land in
//!   whatever region `native::ambient_region()` names and fall back to
//!   the process root only when no named region is open.
//!
//!   *History, because the reasoning here was wrong for four sprints.*
//!   `73ea338` realized the ambient region as the PROCESS-LIFETIME root
//!   unconditionally, and argued it was "the semantically correct
//!   region, not an approximation", because `region` blocks owned no
//!   str materializations yet and `main`'s enclosing region is exactly
//!   the process. The first half stopped being true at `fa1ede7`, when
//!   containers learned to charge named regions; the note was not
//!   revisited, so a `region scratch { }` reclaimed a `List`'s storage
//!   and none of the string work beside it. The claim that the
//!   difference "cannot be observed without raw-pointer reads" was
//!   wrong too: it is observable through `region_bytes`, through
//!   `live_region_bytes`, through a `[mem.region.cap]` budget, and —
//!   most sharply — through RSS, at 481.8 MB against 2.5 MB on
//!   wolf-lang#191's own 20k-iteration shape.
//! - **Growth is arena-shaped.** A growable buffer (strbuf, List) that
//!   outgrows its chunk copies into a fresh chunk and ABANDONS the old
//!   bytes to the arena — regions reclaim wholesale, never per-object
//!   (`[mem.region.intra.2]`); the debug tier pays memory for
//!   simplicity, the same trade the first bump allocator made.
//! - **Interpolation materializes through a strbuf.** Lowering emits
//!   `strbuf_new` → per-segment appends (literal chunks from rodata,
//!   holes through the SAME packed-spec renderers the `5be3dd2` print path
//!   uses — parity with the checked executor's `eval_string` is by
//!   construction, the fmt_parity precedent) → `strbuf_finish`, which
//!   copies the built bytes into the ambient region and returns the
//!   `{ptr, len}` pair through a caller stack slot.
//! - **Out-parameters, not multi-returns.** Every shim returning a
//!   `str` writes `{ptr: i64, len: i64}` through a 16-byte out slot
//!   the caller owns; the scalar return (where present) carries the
//!   hit/miss or error code. This keeps the whole family inside the
//!   frozen all-`i64` runtime-symbol shape — no ABI novelty at
//!   the debug tier.
//! - **Misses are codes, never traps.** `get`/`strip_*`/`find` report
//!   miss as a return code; LOWERING decides between building a
//!   `{none}` row (`s.get(..)`) and trapping `bounds` (`s[a..b]`) —
//!   the runtime has one entry for both, exactly the `[mem.str.get]`
//!   "same domain" law.
//! - **Semantics are the checked lane's, function by function.** Every
//!   algorithm below is the same Rust `std::str` call the checked
//!   executor makes (`ubcheck.rs`'s str method arm), so native/checked
//!   stdout parity is by construction. The two runtime-condition
//!   refusals the checked lane makes (`split`/`count`/`replace` of an
//!   EMPTY needle — refusals, because no ruling exists yet) cannot be
//!   refusals at native run time; they take the documented DETERMINISTIC
//!   placeholders (`count` = 0, `split` = the whole string as one
//!   element, `replace` = identity) pending the spec ruling. Corpus
//!   programs that exercise them are unsupported on the checked lane
//!   and outside the parity gate.
//!
//! `str` values handed to these shims are valid UTF-8 by construction
//! (the language admits no other `str`); the shims trust it.
//!
//! # The byte view (wolf-lang#80)
//!
//! `bytes()` used to MATERIALIZE — `__wolf_rt_str_bytes` built a
//! `List[int]`, eight heap bytes per input byte (the byte type did not
//! exist yet), so every string kernel
//! in the M2 suite measured an allocation (family D at 0.015x). It is
//! now a **view**, and the view is the receiver's own `{ptr, len}`
//! pair: the same two words a `str` is, and the same two words every
//! zero-copy result in this file already was (`trim`, `get`,
//! `strip_*`, the `split`/`words`/`lines` elements). One
//! representation, one lifetime story — a view borrows exactly the
//! storage a subslice borrows, so nothing new can dangle that a
//! subslice could not.
//!
//! Element access is compiled, not called: lowering emits `ptr.off` at
//! stride 1 plus `load.i8` (`c7b7f02`'s gep+load at the stride bytes
//! actually have; the element is a `byte` since wolf-lang#236, and the `zext`
//! sits at the operator that widens it), with the bounds check in the
//! caller where the range analysis can see it. So `wolf_rt` owns no
//! byte-view entry point at all — which is the point.
//!
//! **What the view cannot do.** It cannot be written: lowering emits no
//! store path for it, the surface already refuses to name a temporary as
//! a mutable place (E0804/E1009 for `s.bytes().push(1)` and
//! `(mut s.bytes()).push(1)`), and lowering refuses the mutators on top
//! of that. It cannot become a `str` by CASTING: the two str-producing
//! entries here (`str_get`, and the `s[a..b]` lowering that mirrors it)
//! only ever narrow an ALREADY-valid `str` on code-point boundaries.
//!
//! # The byte source (`e794ea7`, wolf-lang#58)
//!
//! The first byte tier was one-way on purpose — a view and no source —
//! and its plan named the missing half: a `List[byte] -> str ! {utf8}` primitive
//! (`List[int]` until wolf-lang#236, wolf-lang#231) that VALIDATES, because an
//! unchecked one is the forging hole rather than the fix.
//! [`__wolf_rt_str_from_utf8`] is that half, and it is the only
//! operation in the language that builds a `str` out of arbitrary
//! bytes. Its failure is a ROW (`utf8`), not a trap and not
//! undefined behaviour: refusing bytes is an outcome a caller handles,
//! which is what lets wolf-std finally write `bytes.to_str`. So "every
//! `str` in a wolf program is valid UTF-8" stays a theorem: narrowing
//! preserves it, and construction checks it.
//!
//! Two entries here are kept deliberately even though the compiler no
//! longer calls them on the hot path:
//!
//! - [`__wolf_rt_str_bytes`] is the MATERIALIZING fallback. A view that
//!   has to become a first-class `List[byte]` value (a binding, an
//!   argument, a return) still goes through it — one 1-byte-element
//!   list at exact capacity since wolf-lang#236.
//! - [`__wolf_rt_str_get`] is the reference semantics for the inline
//!   domain test, and the C-ABI entry for an FFI caller. Its domain and
//!   the compiled test are pinned equal by
//!   `inline_domain_matches_the_shim` below — the `[mem.str.get]`
//!   "same domain" law, checked rather than asserted.
//!
//! # The separator set (`27cdb14`, wolf-lang#95)
//!
//! `words`/`lines`/`split` used to be spelled as whatever Rust's
//! `std::str` did — `split_whitespace`, `lines`, `split` — which meant
//! the *definition* of a wolf program's word boundaries lived in this
//! crate's host library. `[mem.str.ws]` ends that: the separator set is
//! Unicode `White_Space`, twenty-five scalars, written down and FROZEN
//! at v1. [`ws_at`] is that clause as code, and it is the only place in
//! the runtime that decides what a separator is — `words` and the
//! `trim` family both go through it, and [`words_of`]/[`lines_of`] are
//! the `[mem.str.words]`/`[mem.str.lines]` walks spelled out rather
//! than delegated.
//!
//! The compiler does not CALL any of it on the hot path: `for w in
//! s.words()` lowers to the same decision tree inline (`wolf_wir`'s
//! `ws_at_inline`), and `ws_inline_matches_the_shim` below pins the two
//! equal over every scalar — the `inline_domain_matches_the_shim`
//! precedent, one clause with two spellings that are checked against
//! each other instead of trusted to match.

use std::cell::Cell;
use std::sync::Mutex;

use crate::io::{
    f64_shortest, render_bool_packed, render_f64_packed, render_i64_packed, render_str_packed,
};

// ------------------------------------------------ the ambient region --
//
// # Design note: the root arena takes no lock per allocation (wolf-lang#649)
//
// **What the lock was for.** Until wolf-lang#649 the process root — where an
// allocation lands when no `region` is open (`[mem.region.create.3]`)
// — was ONE bump window over a list of chunks behind one `Mutex`, and
// every `list::alloc_in(null)` took it: every list header, every list
// growth, every `str` materialized with no region open. The lock
// guarded exactly two words (the bump offset and the chunk list); it
// existed only because every thread bumped the same window. lobo#63
// measured it as the largest user-space cost on a lobo hand
// (wolf-lang#635: 7.4 % self there, 12.6 % on wolf-lang#649's re-derivation —
// an uncontended lock/unlock pair per allocation on a one-thread
// hand), and wolf-book#59 measured the contended case (#421: `par` over an
// allocating `f` slower than serial, seconds of kernel time queueing
// on the futex).
//
// **The options.** (a) A lock-free bump: one shared atomic offset per
// chunk, `fetch_add` per allocation. It removes the futex but keeps a
// contended cache line and an atomic RMW on every allocation, and
// chunk replacement is still a lock or a CAS loop. (b) Per-region
// arenas for tasks (#421: each `par` worker allocates in
// its own region): a semantic change to where a task's allocations
// land, owed its own lane, and it does nothing for a one-thread
// lobo hand, which allocates in the root. (c) **Per-thread windows over
// a shared, never-freed chunk list** — the recommendation, and what is
// built here: each thread bumps its own window `[cur, end)` in a
// thread-local with no atomic and no lock; the lock is taken only to
// REFILL (once per `CHUNK_MIN` bytes, or for one oversized ask), so it
// is out of the per-allocation path on both the one-thread and the
// contended shape.
//
// **The memory-safety argument.**
// 1. *Lifetime.* Every byte the root hands out lies in a `Chunk` owned
//    by `AMBIENT.chunks`, a `static` that is only ever pushed to: no
//    chunk is freed or moved for the life of the process, whatever
//    thread made it and whether that thread still exists. So a pointer
//    the root returned is valid on every thread forever — exactly the
//    contract the single arena had ("never fails, never frees"), and
//    the reason a `str` may cross a channel, a `par` join or a proc
//    boundary without a copy.
// 2. *Exclusivity.* A window is owned by exactly one party at a time:
//    one thread's `WINDOW`, or `AMBIENT.tails`/`AMBIENT.shared` under
//    the lock. Ownership moves only under the lock (refill adopts a
//    tail or a fresh chunk; a thread's exit parks its unused tail), so
//    no two threads ever bump the same window and no byte is handed out
//    twice (`concurrent_allocations_never_overlap`).
// 3. *Thread exit.* `Window`'s destructor parks the unused tail (it
//    frees nothing — the chunk is the static's); an allocation on a
//    thread whose `WINDOW` is already destroyed (a later TLS destructor)
//    takes the locked shared window, trunk's path, so it is correct at
//    any point in teardown (`a_dead_threads_strings_outlive_it`).
// 4. *Visibility.* The lock never published the BYTES of an
//    allocation, only the bump offset: a reader on another thread sees
//    a `str`'s bytes through whatever synchronized the pointer's
//    hand-off (a channel send, a join, a region transfer —
//    `[conc.mm.hb.*]`), exactly as before.
// 5. *Re-entrancy.* No signal handler in this runtime allocates (the
//    signal path writes one byte to a self-pipe; the stack-overflow
//    reporter writes and exits), and nothing between reading and
//    writing `cur` can call back into the allocator, so the window is
//    never re-entered mid-bump. Tasks are OS threads with their own
//    stacks (no green threads), so a task never changes threads
//    under a window it is using.
//
// **Cost.** One thread-local window per thread that has allocated in
// the root: at most `CHUNK_MIN` of address space each (uninitialized in
// release, so untouched pages cost no RSS; debug zeroes, as every
// chunk always has). A tail of `TAIL_MIN` or more is parked when its
// thread exits and adopted by the next refill, so threads that come and
// go (procs, pool workers that retire) do not leak a window each.
//
// **No new rule.** The root's meaning is unchanged — process lifetime,
// never freed, readable from every thread — so the checked machine and
// lupin, which model the root region and no lock, mirror nothing.
// `[conc.task.par.cost]`'s sentence that the root "serializes
// allocation behind one lock" is rewritten to say what is true now.

const CHUNK_MIN: usize = 64 * 1024;
const ALIGN: usize = 16;
/// An ask at least this large gets a chunk of its own and leaves the
/// thread's window as it was (replacing a mostly-unused window for one
/// big ask would strand the rest of it).
const OWN_CHUNK: usize = CHUNK_MIN / 4;
/// A tail shorter than this is not worth parking: its bytes stay owned
/// by the chunk list and are simply never handed out.
const TAIL_MIN: usize = 4096;
/// Parked tails kept for adoption; past this a tail is dropped (only
/// its address range — the bytes stay owned by the chunk list).
const TAILS_MAX: usize = 4096;

/// The root arena's shared state, behind the one lock the refill path
/// takes.
struct Root {
    /// Raw `MaybeUninit` capacity, same rule as a region's chunks
    /// (`crate::native::Chunk`): the Rust side never reads these bytes.
    /// Only ever pushed to — the lifetime half of the design note.
    chunks: Vec<crate::native::Chunk>,
    /// Unused windows `(cur, end)` parked by exited threads (and by a
    /// refill that replaced a still-useful window), adoptable by the
    /// next refill on any thread.
    tails: Vec<(usize, usize)>,
    /// The window for allocations on a thread whose `WINDOW` is gone
    /// (TLS teardown) — bumped under the lock, the pre-s222 path.
    shared: (usize, usize),
}

static AMBIENT: Mutex<Root> = Mutex::new(Root {
    chunks: Vec::new(),
    tails: Vec::new(),
    shared: (0, 0),
});

impl Root {
    /// A fresh chunk of at least `cap` bytes; its whole span as a window.
    fn fresh(&mut self, cap: usize) -> (usize, usize) {
        // #113: no zeroing (the control experiment convicted this path
        // — ambient chunks zeroed in full made the no-region variant
        // 1.65x slower than the region pair). Same debug/release split
        // as `native::new_chunk`, same E1001/L1 reasoning. No pooling:
        // the root arena never frees.
        let mut c = crate::native::new_chunk(cap);
        let start = c.as_mut_ptr() as usize;
        self.chunks.push(c);
        (start, start + cap)
    }

    /// Park a window if it is worth adopting later.
    fn park(&mut self, (cur, end): (usize, usize)) {
        if end - cur >= TAIL_MIN && self.tails.len() < TAILS_MAX {
            self.tails.push((cur, end));
        }
    }

    /// Take a parked window that fits `size`.
    fn adopt(&mut self, size: usize) -> Option<(usize, usize)> {
        let i = self.tails.iter().position(|&(c, e)| e - c >= size)?;
        Some(self.tails.swap_remove(i))
    }
}

/// One thread's bump window. Addresses, not pointers: the window owns
/// nothing — the bytes are `AMBIENT.chunks`'s.
struct Window {
    cur: Cell<usize>,
    end: Cell<usize>,
}

impl Drop for Window {
    /// Thread exit: park the unused tail for the next thread. Frees
    /// nothing.
    fn drop(&mut self) {
        let w = (self.cur.get(), self.end.get());
        if w.1 > w.0 {
            AMBIENT.lock().unwrap_or_else(|p| p.into_inner()).park(w);
        }
    }
}

thread_local! {
    static WINDOW: Window = const {
        Window {
            cur: Cell::new(0),
            end: Cell::new(0),
        }
    };
}

/// Bump-allocate `size` bytes (16-aligned) in the process ambient
/// region. Never fails, never frees; zero-size asks get a distinct
/// aligned pointer. The common path is this thread's window and takes
/// no lock (the design note above).
pub(crate) fn ambient_alloc(size: usize) -> *mut u8 {
    #[cfg(feature = "payload-observe")]
    crate::payload_observer::allocation();
    let size = size.next_multiple_of(ALIGN).max(ALIGN);
    let hit = WINDOW.try_with(|w| {
        let cur = w.cur.get();
        if w.end.get() - cur >= size {
            w.cur.set(cur + size);
            cur
        } else {
            0
        }
    });
    match hit {
        Ok(p) if p != 0 => p as *mut u8,
        _ => ambient_refill(size),
    }
}

/// The slow path: this thread's window cannot take `size` (or the
/// thread's `WINDOW` is already destroyed). The one place the root's
/// lock is taken.
#[cold]
#[inline(never)]
fn ambient_refill(size: usize) -> *mut u8 {
    let mut root = AMBIENT.lock().unwrap_or_else(|p| p.into_inner());
    if size >= OWN_CHUNK {
        // A chunk of its own; the thread's window is left as it was.
        return root.fresh(size).0 as *mut u8;
    }
    let (cur, end) = root.adopt(size).unwrap_or_else(|| root.fresh(CHUNK_MIN));
    let placed = WINDOW.try_with(|w| {
        let old = (w.cur.get(), w.end.get());
        w.cur.set(cur + size);
        w.end.set(end);
        old
    });
    match placed {
        Ok(old) => {
            root.park(old);
            cur as *mut u8
        }
        Err(_) => {
            // TLS teardown: the window just taken goes back, and the
            // locked shared window serves this ask.
            root.park((cur, end));
            let (sc, se) = root.shared;
            if se - sc < size {
                let fresh = root.adopt(size).unwrap_or_else(|| root.fresh(CHUNK_MIN));
                let old = core::mem::replace(&mut root.shared, fresh);
                root.park(old);
            }
            let p = root.shared.0;
            root.shared.0 += size;
            p as *mut u8
        }
    }
}

/// Copy `bytes` into the process ROOT arena, returning the stable
/// pointer. Callers that must charge the CURRENT region want
/// [`region_copy`] instead; this one is the root-only path
/// `list::alloc_in` falls back to when no named region is open.
pub(crate) fn ambient_copy(bytes: &[u8]) -> *const u8 {
    let p = ambient_alloc(bytes.len());
    if !bytes.is_empty() {
        unsafe { core::ptr::copy_nonoverlapping(bytes.as_ptr(), p, bytes.len()) };
    }
    p
}

/// wolf-lang#373 (wolf-lang#191): copy `bytes` into the **current** region —
/// the ambient one `[mem.region.create.3]` names, which is the process
/// root only when no named region is open.
///
/// This is the seam the module header above owed to c09. `List` has
/// charged the current region since s76/#81 (`list::new_list` reads
/// `native::ambient_region()` and remembers it in the header); `str`
/// did not, so a `region scratch { }` block reclaimed a list's storage
/// and not one byte of the string work beside it. Every materializing
/// shim in this file funnels through [`write_owned`], so routing that
/// one function through `list::alloc_in` closes the seam for
/// interpolation, `upper`/`lower`, `repeat`, `replace` and
/// `from_utf8` at once — the same dispatch, the same two cases, one
/// authority for where bytes go.
pub(crate) fn region_copy(bytes: &[u8]) -> *const u8 {
    let p = crate::list::alloc_in(crate::native::ambient_region(), bytes.len());
    if !bytes.is_empty() {
        unsafe { core::ptr::copy_nonoverlapping(bytes.as_ptr(), p, bytes.len()) };
    }
    p
}

/// A host builtin's current-region text result. Empty text needs no storage.
pub(crate) fn host_region_copy(bytes: &[u8]) -> *const u8 {
    if bytes.is_empty() {
        b"".as_ptr()
    } else {
        region_copy(bytes)
    }
}

// ----------------------------------------------------- str plumbing ---

/// Rebuild the `&str` behind a `{ptr, len}` pair.
///
/// # Safety
///
/// `ptr` must address `len` bytes of valid UTF-8 (every wolf `str` is).
pub(crate) unsafe fn view<'a>(ptr: i64, len: i64) -> &'a str {
    if ptr == 0 || len <= 0 {
        return "";
    }
    let bytes = unsafe { core::slice::from_raw_parts(ptr as *const u8, len as usize) };
    unsafe { core::str::from_utf8_unchecked(bytes) }
}

/// Write a `{ptr, len}` pair through an out slot.
///
/// # Safety
///
/// `out` must address 16 writable bytes.
pub(crate) unsafe fn write_pair(out: i64, ptr: i64, len: i64) {
    let o = out as *mut i64;
    unsafe {
        o.write(ptr);
        o.add(1).write(len);
    }
}

/// Write one machine word through an out slot (the single-value
/// twin of [`write_pair`]: a list header, a size, a timestamp).
///
/// # Safety
///
/// `out` must address 8 writable bytes.
pub(crate) unsafe fn write_word(out: i64, v: i64) {
    unsafe { (out as *mut i64).write(v) };
}

/// Materialize `s` in the ambient region and write its pair. Since
/// wolf-lang#373 (wolf-lang#191) the ambient region is the one the program is
/// actually in, not the process root.
unsafe fn write_owned(out: i64, s: &str) {
    let p = region_copy(s.as_bytes());
    unsafe { write_pair(out, p as i64, s.len() as i64) };
}

// -------------------------------------------------------- the strbuf --

/// Interpolation buffers a thread keeps between uses (wolf-lang#649,
/// wolf-lang#635). Interpolations nest (a hole can itself
/// interpolate), so it is a small stack rather than one slot.
const STRBUF_POOL: usize = 8;
/// A buffer that grew past this goes back to the host at `finish`
/// rather than being kept: one huge interpolation must not pin its
/// capacity for the thread's life.
const STRBUF_KEEP: usize = 64 * 1024;

thread_local! {
    // The handle a strbuf hands to compiled code IS the `Box`'s
    // pointer, so the pool keeps the boxes: pooling bare `String`s
    // would put a `Box` malloc and free back on every interpolation.
    #[allow(clippy::vec_box)]
    static STRBUFS: core::cell::RefCell<Vec<Box<String>>> =
        const { core::cell::RefCell::new(Vec::new()) };
}

/// `strbuf.new` — an interpolation buffer (a Rust `String`; `finish`
/// copies the bytes into the ambient region). Since wolf-lang#649 (#635) the
/// buffer comes from this thread's pool and `finish` returns it there
/// with its capacity, so once warm an interpolation asks the host
/// allocator for nothing — lobo#63's profile had a `Box` malloc, a
/// `realloc` per doubling and a free on every one.
#[unsafe(no_mangle)]
pub extern "C" fn __wolf_rt_strbuf_new() -> i64 {
    let pooled = STRBUFS.try_with(|p| p.borrow_mut().pop()).ok().flatten();
    Box::into_raw(pooled.unwrap_or_default()) as i64
}

unsafe fn buf<'a>(handle: i64) -> &'a mut String {
    unsafe { &mut *(handle as *mut String) }
}

/// Append a str segment under the packed `spec` (0 = raw bytes).
///
/// # Safety
///
/// `handle` from [`__wolf_rt_strbuf_new`], unfinished; `ptr`/`len` a
/// valid str pair.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __wolf_rt_strbuf_str(handle: i64, ptr: i64, len: i64, spec: i64) {
    let s = unsafe { view(ptr, len) };
    let b = unsafe { buf(handle) };
    if spec == 0 {
        b.push_str(s);
    } else {
        b.push_str(&render_str_packed(s, spec));
    }
}

/// Append a decimal (or spec-rendered) integer hole. Bit 14 of the
/// spec marks the value unsigned, exactly as in the `5be3dd2` write shims.
///
/// # Safety
///
/// `handle` from [`__wolf_rt_strbuf_new`], unfinished.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __wolf_rt_strbuf_i64(handle: i64, v: i64, spec: i64) {
    let b = unsafe { buf(handle) };
    if spec == 0 {
        // wolf-lang#649: formatted in place — `v.to_string()` was a String
        // allocated and freed per hole.
        use core::fmt::Write as _;
        let _ = write!(b, "{v}");
    } else {
        b.push_str(&render_i64_packed(v, spec));
    }
}

/// Append a `true`/`false` hole. `i8` — WIR bools cross the call
/// boundary as one byte, exactly as in the `5be3dd2` write shims.
///
/// # Safety
///
/// `handle` from [`__wolf_rt_strbuf_new`], unfinished.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __wolf_rt_strbuf_bool(handle: i64, v: i8, spec: i64) {
    let b = unsafe { buf(handle) };
    if spec == 0 {
        b.push_str(if v != 0 { "true" } else { "false" });
    } else {
        b.push_str(&render_bool_packed(v != 0, spec));
    }
}

/// Append an `f64` hole (shortest round-trip without a spec — the
/// wolf-std `decimal.to_str` layout, same as print).
///
/// # Safety
///
/// `handle` from [`__wolf_rt_strbuf_new`], unfinished.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __wolf_rt_strbuf_f64(handle: i64, v: f64, spec: i64) {
    let b = unsafe { buf(handle) };
    if spec == 0 {
        b.push_str(&f64_shortest(v));
    } else {
        b.push_str(&render_f64_packed(v, spec));
    }
}

/// Append a `char` hole (`a900b8c`): the CHARACTER's UTF-8 encoding,
/// never the code-point number. The scalar arrives widened to `i64`
/// (the i32 value zero-extended at the call site, like every sub-word
/// scalar crossing this boundary); the compiled lanes guarantee it is
/// a Unicode scalar — a value that is not one is a lane bug, rendered
/// as U+FFFD rather than UB. A spec applies the str surface
/// (fill/align/width) to the encoded character.
///
/// # Safety
///
/// `handle` from [`__wolf_rt_strbuf_new`], unfinished.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __wolf_rt_strbuf_char(handle: i64, v: i64, spec: i64) {
    let c = u32::try_from(v)
        .ok()
        .and_then(char::from_u32)
        .unwrap_or('\u{FFFD}');
    let b = unsafe { buf(handle) };
    if spec == 0 {
        b.push(c);
    } else {
        let mut tmp = [0u8; 4];
        b.push_str(&render_str_packed(c.encode_utf8(&mut tmp), spec));
    }
}

/// Copy the built bytes into the ambient region; write the `{ptr,
/// len}` pair through `out`; return the buffer to the thread's pool
/// (wolf-lang#649) or, past `STRBUF_KEEP`, to the host.
///
/// # Safety
///
/// `handle` from [`__wolf_rt_strbuf_new`] — dead after this call.
/// `out` must address 16 writable bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __wolf_rt_strbuf_finish(handle: i64, out: i64) {
    let mut s = unsafe { Box::from_raw(handle as *mut String) };
    unsafe { write_owned(out, &s) };
    if s.capacity() <= STRBUF_KEEP {
        s.clear();
        let _ = STRBUFS.try_with(|p| {
            let mut p = p.borrow_mut();
            if p.len() < STRBUF_POOL {
                p.push(s);
            }
        });
    }
}

/// Finish a test diagnostic into the trap report, not the program's arena.
/// Diagnostic formatting must not turn `trap(assert)` into a region-cap trap.
///
/// # Safety
/// `handle` came from `__wolf_rt_strbuf_new` and has not been finished.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __wolf_rt_assert_buf(tag: i64, handle: i64) {
    // SAFETY: the compiler hands over this live buffer exactly once.
    let value = unsafe { Box::from_raw(handle as *mut String) };
    crate::native::store_assert_detail(tag, *value);
}

// ------------------------------------------ the separator set (`27cdb14`) --

/// `[mem.str.ws]` — is a `White_Space` scalar encoded at the front of
/// `b`, and how many bytes wide is it?
///
/// `Some(width)` when the scalar starting at `b[0]` is one of the
/// twenty-five, `None` otherwise. `None` covers continuation bytes by
/// construction (no continuation byte is a lead byte of anything), which
/// is what lets a caller step one byte at a time through a NON-separator
/// run without ever mistaking the tail of a code point for a boundary.
///
/// Shape, and why it is a decision tree rather than a table. The set is
/// six ASCII scalars plus nineteen that all live behind four lead bytes
/// (`C2`, `E1`, `E2`, `E3`), so the ASCII half is two integer compares —
/// `b == 0x20`, or `b - 9` unsigned-below-5 — and the rest is a branch
/// that ordinary text never takes. An A/B over the `word_count` buffer
/// measured the two compares at 0.491 ns/byte against 1.003 for a
/// 256-byte lookup table and 0.513 for a 64-bit shift-mask: the table
/// loses because it turns a pure-ALU predicate into a load per byte,
/// which also stops the scan vectorizing. Data beat the table, so data
/// it is.
pub(crate) fn ws_at(b: &[u8]) -> Option<usize> {
    let b0 = *b.first()?;
    if b0 < 0x80 {
        // U+0020, and U+0009..U+000D as one unsigned range.
        return (b0 == 0x20 || b0.wrapping_sub(0x09) <= 4).then_some(1);
    }
    let b1 = *b.get(1)?;
    match b0 {
        // U+0085 NEL, U+00A0 NO-BREAK SPACE.
        0xC2 => (b1 == 0x85 || b1 == 0xA0).then_some(2),
        0xE1..=0xE3 => {
            let b2 = *b.get(2)?;
            let hit = match b0 {
                // U+1680 OGHAM SPACE MARK.
                0xE1 => b1 == 0x9A && b2 == 0x80,
                0xE2 => {
                    // U+2000..U+200A, then U+2028/U+2029/U+202F, then
                    // U+205F behind the other continuation byte.
                    (b1 == 0x80
                        && (b2.wrapping_sub(0x80) <= 0x0A
                            || b2 == 0xA8
                            || b2 == 0xA9
                            || b2 == 0xAF))
                        || (b1 == 0x81 && b2 == 0x9F)
                }
                // U+3000 IDEOGRAPHIC SPACE.
                _ => b1 == 0x80 && b2 == 0x80,
            };
            hit.then_some(3)
        }
        _ => None,
    }
}

/// `[mem.str.words]` — the maximal non-empty runs of non-separator
/// scalars, as zero-copy subslices. Never yields an empty piece; a run
/// of separators is one boundary; leading and trailing separators yield
/// nothing. This is the exact walk `wolf_wir` emits inline.
pub(crate) fn words_of(s: &str) -> Vec<&str> {
    let b = s.as_bytes();
    let n = b.len();
    let mut out = Vec::new();
    let mut i = 0;
    loop {
        // Skip separators by the SCALAR's width — stepping by one here
        // would land inside a multi-byte space and open a "word" at a
        // continuation byte.
        while i < n {
            match ws_at(&b[i..]) {
                Some(w) => i += w,
                None => break,
            }
        }
        if i >= n {
            return out;
        }
        let start = i;
        // Run to the next separator one byte at a time: `ws_at` answers
        // `None` for every continuation byte, so this can only stop on a
        // code-point boundary.
        while i < n && ws_at(&b[i..]).is_none() {
            i += 1;
        }
        out.push(&s[start..i]);
    }
}

/// `[mem.str.lines]` — split on LF, absorbing one CR that immediately
/// preceded it. A trailing LF opens no final empty line; a CR with no LF
/// after it stays in the line.
pub(crate) fn lines_of(s: &str) -> Vec<&str> {
    let b = s.as_bytes();
    let n = b.len();
    let mut out = Vec::new();
    let mut i = 0;
    while i < n {
        let start = i;
        let mut j = i;
        while j < n && b[j] != b'\n' {
            j += 1;
        }
        let mut end = j;
        // `j < n` is the "an LF terminated this line" test: only then is
        // a CR part of the terminator rather than part of the text.
        if j < n && end > start && b[end - 1] == b'\r' {
            end -= 1;
        }
        out.push(&s[start..end]);
        i = j + 1;
    }
    out
}

// ----------------------------------------------- the `01ab40c` method set ---

/// Byte equality of two str pairs (1 = equal).
///
/// # Safety
///
/// Both pairs must be valid str pairs.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __wolf_rt_str_eq(ap: i64, al: i64, bp: i64, bl: i64) -> i64 {
    i64::from(unsafe { view(ap, al) == view(bp, bl) })
}

/// Byte-lexicographic order (`[mem.str.order]`): -1 / 0 / 1.
///
/// # Safety
///
/// Both pairs must be valid str pairs.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __wolf_rt_str_cmp(ap: i64, al: i64, bp: i64, bl: i64) -> i64 {
    match unsafe { view(ap, al).as_bytes().cmp(view(bp, bl).as_bytes()) } {
        core::cmp::Ordering::Less => -1,
        core::cmp::Ordering::Equal => 0,
        core::cmp::Ordering::Greater => 1,
    }
}

/// The boundary primitive (`[mem.str.get]`): the slice `s[a..b]` when
/// defined (1, pair through `out`, zero-copy), the miss code 0 exactly
/// on the checked slice's fault domain — OOB, `b < a`, or an offset
/// splitting a code point.
///
/// # Safety
///
/// A valid str pair; `out` must address 16 writable bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __wolf_rt_str_get(sp: i64, sl: i64, a: i64, b: i64, out: i64) -> i64 {
    let s = unsafe { view(sp, sl) };
    if a < 0 || b < a || b > s.len() as i64 {
        return 0;
    }
    let (a, b) = (a as usize, b as usize);
    if !s.is_char_boundary(a) || !s.is_char_boundary(b) {
        return 0;
    }
    unsafe { write_pair(out, sp + a as i64, (b - a) as i64) };
    1
}

/// The longest needle that takes the byte loop rather than the
/// general searcher (wolf-lang#350, wolf-lang#335). Four covers every needle a
/// wire-format parser splits on.
const SHORT_NEEDLE: usize = 4;

/// `find` / `rfind` with a short-needle fast path.
///
/// `str::find` with a `&str` pattern constructs a `StrSearcher` — the
/// Two-Way preprocessing: critical factorization, period, byteset — on
/// EVERY call, and then runs it. lobo#13's profile (v0.2.11, linux,
/// `perf record` on one serving hand under four `ab -k -c 8`) put the
/// family at **1.9%** of a keepalive request's cpu, the third largest
/// user-space row on the serving path, with `StrSearcher::new` alone
/// at 0.69% — the construction, not the search. A request parser's
/// needles are one to four bytes (`"\r\n"` for the head cut and the
/// line split, `":"` for a header name, `" "` for the request line,
/// `"/"` and `"?"` for the path) and at those lengths the setup costs
/// more than the whole scan of a 117-byte head. `core` already
/// special-cases a `char` pattern to memchr; a one-byte `&str` pattern
/// took the general searcher, and a program cannot write around it —
/// `"\r\n"` has no `char` spelling.
///
/// Byte search is exact for `str`: UTF-8 is self-synchronizing, so a
/// valid sequence can only ever match at a character boundary. The dependency-thin rule
/// keeps this crate's dependency list to `libc`, so this is the byte
/// loop and not the `memchr` crate.
fn str_find(s: &str, n: &str, rev: bool) -> Option<usize> {
    let (h, p) = (s.as_bytes(), n.as_bytes());
    if p.is_empty() {
        // `core`'s own answer, and `[mem.str.empty]`'s (#56): the
        // empty needle is found at the near end.
        return Some(if rev { h.len() } else { 0 });
    }
    if p.len() > h.len() {
        return None;
    }
    if p.len() > SHORT_NEEDLE {
        return if rev { s.rfind(n) } else { s.find(n) };
    }
    let first = p[0];
    let last = h.len() - p.len();
    if rev {
        let mut i = last;
        loop {
            if h[i] == first && h[i + 1..i + p.len()] == p[1..] {
                return Some(i);
            }
            if i == 0 {
                return None;
            }
            i -= 1;
        }
    } else {
        let mut i = 0;
        while i <= last {
            let off = h[i..=last].iter().position(|&c| c == first)?;
            let j = i + off;
            if h[j + 1..j + p.len()] == p[1..] {
                return Some(j);
            }
            i = j + 1;
        }
        None
    }
}

/// `find` (rev = 0) / `rfind` (rev = 1): the byte offset, or -1 miss.
///
/// # Safety
///
/// Both pairs must be valid str pairs.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __wolf_rt_str_find(sp: i64, sl: i64, np: i64, nl: i64, rev: i64) -> i64 {
    let (s, n) = unsafe { (view(sp, sl), view(np, nl)) };
    str_find(s, n, rev != 0).map_or(-1, |o| o as i64)
}

/// `starts_with` (0) / `ends_with` (1) / `contains` (2) — 1 = hit.
///
/// # Safety
///
/// Both pairs must be valid str pairs.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __wolf_rt_str_probe(sp: i64, sl: i64, np: i64, nl: i64, mode: i64) -> i64 {
    let (s, n) = unsafe { (view(sp, sl), view(np, nl)) };
    i64::from(match mode {
        // `starts_with`/`ends_with` need no fast path: `core`
        // specializes a `&str` pattern there to a bounded compare with
        // no searcher. `contains` is `find(..).is_some()` and pays the
        // whole construction (wolf-lang#335).
        0 => s.starts_with(n),
        1 => s.ends_with(n),
        _ => str_find(s, n, false).is_some(),
    })
}

/// Non-overlapping occurrence count. Empty needle: 0 — an empty
/// needle matches nothing, ruled by [mem.str.empty] (#56); every
/// lane answers the same.
///
/// # Safety
///
/// Both pairs must be valid str pairs.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __wolf_rt_str_count(sp: i64, sl: i64, np: i64, nl: i64) -> i64 {
    let (s, n) = unsafe { (view(sp, sl), view(np, nl)) };
    if n.is_empty() {
        return 0;
    }
    s.matches(n).count() as i64
}

/// `trim` (0) / `trim_start` (1) / `trim_end` (2) — zero-copy: the
/// pair through `out` is a subslice of the receiver's bytes.
///
/// The separator set is `[mem.str.ws]`'s, through [`ws_at`], and not the
/// host library's `char::is_whitespace`: the clause froze the set at
/// twenty-five scalars, and a delegated `str::trim` would quietly track
/// whatever the build's Rust believes instead.
///
/// # Safety
///
/// A valid str pair; `out` must address 16 writable bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __wolf_rt_str_trim(sp: i64, sl: i64, mode: i64, out: i64) {
    let s = unsafe { view(sp, sl) };
    let (lo, hi) = trim_bounds(s, mode);
    let t = &s[lo..hi];
    let off = t.as_ptr() as i64 - s.as_ptr() as i64;
    let ptr = if sl == 0 { sp } else { sp + off };
    unsafe { write_pair(out, ptr, t.len() as i64) };
}

/// The `[mem.str.ws]` trim as byte bounds: `s[lo..hi]` is `s` with
/// its leading (`mode` 0 or 1) and trailing (`mode` 0 or 2) separator
/// runs removed. Shared by `trim`'s three modes and by `to_int`, so
/// the parse ignores exactly the whitespace `trim` removes.
fn trim_bounds(s: &str, mode: i64) -> (usize, usize) {
    let b = s.as_bytes();
    let mut lo = 0usize;
    if mode != 2 {
        while let Some(w) = ws_at(&b[lo..]) {
            lo += w;
        }
    }
    let mut hi = b.len();
    if mode != 1 {
        // Backwards, and only over the trailing run: step off the
        // continuation bytes to reach the last scalar's lead byte, then
        // ask the same predicate. `str::trim_end` is O(trailing) and so
        // is this — a forward rescan would have made trimming a long
        // string of two spaces cost its whole length.
        while hi > lo {
            let mut st = hi - 1;
            while st > lo && (b[st] & 0xC0) == 0x80 {
                st -= 1;
            }
            if ws_at(&b[st..]).is_none() {
                break;
            }
            hi = st;
        }
    }
    (lo, hi)
}

/// `to_int() -> int ! {parse}` (wolf-lang#269, wolf-lang#263) — the parsed
/// `i64` through `out`, 0 on success; 1 is the `parse` row (spelled
/// `NotAnInt` until wolf-lang#272, #265).
/// `[mem.str.to_int]` (wolf-lang#272, #265) is the clause this implements.
///
/// The text is trimmed with `[mem.str.ws]`'s set (the trim above, so
/// `"  7  ".to_int()` and `"  7  ".trim().to_int()` are one value),
/// then read as an optionally signed (`+`/`-`) run of ASCII digits —
/// `i64::from_str`'s grammar, which is also the reference
/// interpreter's: leading zeros are digits, `_`, a radix prefix, a
/// fraction, an exponent, an interior space, a lone sign, an empty
/// text and a non-ASCII digit are all the row. A value outside `int`'s range is
/// the row as well: there is no `int` the text names, and X3's
/// checked arithmetic never answers with a quiet wrap. That last one
/// was the one input the two implementations parted on (lupin parsed
/// to `i128` and answered `9223372036854775808 : i64`, wolf-interp#69);
/// lupin 0.1.28 rows it too, so `corpus/strings/to_int.lu` pins it
/// differentially now and this test is no longer its only reader.
///
/// # Safety
///
/// A valid str pair; `out` must address 8 writable bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __wolf_rt_str_to_int(sp: i64, sl: i64, out: i64) -> i64 {
    let s = unsafe { view(sp, sl) };
    let (lo, hi) = trim_bounds(s, 0);
    match s[lo..hi].parse::<i64>() {
        Ok(v) => {
            unsafe { write_word(out, v) };
            0
        }
        Err(_) => 1,
    }
}

/// `lower` (0) / `upper` (1) — Unicode case mapping, materialized in
/// the ambient region.
///
/// # Safety
///
/// A valid str pair; `out` must address 16 writable bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __wolf_rt_str_case(sp: i64, sl: i64, upper: i64, out: i64) {
    let s = unsafe { view(sp, sl) };
    let t = if upper == 0 {
        s.to_lowercase()
    } else {
        s.to_uppercase()
    };
    unsafe { write_owned(out, &t) };
}

/// `strip_prefix` (suffix = 0) / `strip_suffix` (suffix = 1): 1 = hit
/// with the zero-copy rest through `out`, 0 = miss.
///
/// # Safety
///
/// Both pairs valid; `out` must address 16 writable bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __wolf_rt_str_strip(
    sp: i64,
    sl: i64,
    np: i64,
    nl: i64,
    suffix: i64,
    out: i64,
) -> i64 {
    let (s, n) = unsafe { (view(sp, sl), view(np, nl)) };
    let hit = if suffix == 0 {
        s.strip_prefix(n).map(|r| (nl, r.len()))
    } else {
        s.strip_suffix(n).map(|r| (0, r.len()))
    };
    match hit {
        Some((off, len)) => {
            unsafe { write_pair(out, sp + off, len as i64) };
            1
        }
        None => 0,
    }
}

/// `repeat` — `count` copies, materialized. The count is non-negative
/// by the caller's contract: lowering traps `assert` first, ruled by
/// [mem.str.repeat] (#57). The clamp below stays regardless — it is
/// the only thing between a direct FFI caller and
/// `repeat(huge_negative as usize)`.
///
/// wolf-lang#1176: the result is made once, where it is answered: one
/// allocation of its length in the ambient region, filled in place by
/// doubling. It used to be built in a host `String` and then copied
/// into the region, which held two buffers of the result's size at once
/// and freed the first at once. The charge is the allocation the copy
/// made. A length past `isize::MAX` keeps Rust's own refusal.
///
/// # Safety
///
/// A valid str pair; `out` must address 16 writable bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __wolf_rt_str_repeat(sp: i64, sl: i64, count: i64, out: i64) {
    let s = unsafe { view(sp, sl) };
    let count = count.max(0) as usize;
    let Some(len) = s
        .len()
        .checked_mul(count)
        .filter(|&n| n <= isize::MAX as usize)
    else {
        let t = s.repeat(count);
        unsafe { write_owned(out, &t) };
        return;
    };
    crate::observe_payload_copy(len as u64);
    let p = crate::list::alloc_in(crate::native::ambient_region(), len);
    if len > 0 {
        let src = s.as_bytes();
        // SAFETY: `p` addresses `len` writable bytes, and `len` is a
        // nonzero multiple of `src.len()`. Each copy reads the filled
        // prefix `[0, filled)` and writes `[filled, filled + n)`, which
        // do not overlap.
        unsafe {
            if let [b] = src {
                core::ptr::write_bytes(p, *b, len);
            } else {
                core::ptr::copy_nonoverlapping(src.as_ptr(), p, src.len());
                let mut filled = src.len();
                while filled < len {
                    let n = filled.min(len - filled);
                    core::ptr::copy_nonoverlapping(p, p.add(filled), n);
                    filled += n;
                }
            }
        }
    }
    unsafe { write_pair(out, p as i64, len as i64) };
}

/// `replace(from, to)` — materialized. Empty `from`: identity — an
/// empty needle matches nothing, ruled by [mem.str.empty] (#56);
/// every lane answers the same.
///
/// # Safety
///
/// All three pairs valid; `out` must address 16 writable bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __wolf_rt_str_replace(
    sp: i64,
    sl: i64,
    fp: i64,
    fl: i64,
    tp: i64,
    tl: i64,
    out: i64,
) {
    let (s, from, to) = unsafe { (view(sp, sl), view(fp, fl), view(tp, tl)) };
    if from.is_empty() {
        unsafe { write_pair(out, sp, sl) };
        return;
    }
    let t = s.replace(from, to);
    unsafe { write_owned(out, &t) };
}

/// The view family, MATERIALIZED as `List[str]` — the fallback, since
/// `27cdb14`: `for w in s.words()` and its `lines`/`split` siblings walk the
/// receiver inline and never reach here (`[mem.str.view]`). This stays
/// for the positions that need a first-class `List[str]` value — a
/// binding, an argument, a return — exactly as `__wolf_rt_str_bytes`
/// stayed for the byte view.
///
/// `split(sep)` (mode 0, `[mem.str.split]`), `words` (mode 1,
/// `[mem.str.words]`), `lines` (mode 2, `[mem.str.lines]`). Elements are
/// zero-copy subslices of the receiver's bytes; the LIST is the only
/// allocation. Empty separator: the whole string as one element — an
/// empty separator splits nowhere, ruled by [mem.str.empty] (#56) and
/// restated as the `count(sep) + 1` identity in [mem.str.split].
///
/// # Safety
///
/// Both pairs must be valid str pairs.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __wolf_rt_str_split(sp: i64, sl: i64, np: i64, nl: i64, mode: i64) -> i64 {
    let (s, n) = unsafe { (view(sp, sl), view(np, nl)) };
    let parts: Vec<&str> = match mode {
        0 if n.is_empty() => vec![s],
        0 => s.split(n).collect(),
        1 => words_of(s),
        _ => lines_of(s),
    };
    let hdr = crate::list::new_list(16);
    for p in parts {
        let off = if sl == 0 {
            0
        } else {
            p.as_ptr() as i64 - s.as_ptr() as i64
        };
        let pair = [sp + off, p.len() as i64];
        crate::list::push_raw(hdr, pair.as_ptr().cast(), 16);
    }
    hdr as i64
}

/// `bytes()` — the MATERIALIZING fallback: a `List[byte]` (wolf-lang#236,
/// wolf-lang#231 — `List[int]` of i64 cells before) holding a copy of
/// the receiver's octets at exact capacity, the checked lane's
/// `Value::Byte` shape one byte per byte.
///
/// Compiled code no longer calls this to WALK bytes — `for b in
/// s.bytes()`, `s.bytes()[i]` and the `len`/`count`/`is_empty`/`get`/
/// `first`/`last` family read the receiver's `{ptr, len}` pair
/// directly (see the byte-view section of this module's docs). This
/// stays for the positions that need a first-class `List[byte]` value:
/// a binding, a call argument, a return.
///
/// # Safety
///
/// A valid str pair.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __wolf_rt_str_bytes(sp: i64, sl: i64) -> i64 {
    let s = unsafe { view(sp, sl) };
    crate::list::from_bytes(s.as_bytes()) as i64
}

/// `chars()` — code-point iteration, materialized (#17,
/// `[mem.str.chars]`; typed `a900b8c`): a `List[char]` with each
/// Unicode scalar value as a 4-byte element — `char`'s ruled layout,
/// the i32 stride WIR walks. The elements are scalars —
/// `0..=0x10FFFF` minus the surrogate gap, guaranteed by the `str`
/// invariant (every `str` is valid UTF-8, [mem.str.get]) — and a
/// scalar's UTF-8 byte extent is a function of its value
/// (`< 0x80` → 1, `< 0x800` → 2, `< 0x10000` → 3, else 4), so a
/// caller advances a byte cursor by real width; `c as int` names the
/// scalar for that arithmetic. Always materializes: a variable-width
/// decode has no strided walk, so `chars()` has no view tier yet
/// (the pre-s89 `bytes()` posture).
///
/// # Safety
///
/// A valid str pair.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __wolf_rt_str_chars(sp: i64, sl: i64) -> i64 {
    let s = unsafe { view(sp, sl) };
    let hdr = crate::list::new_list(4);
    for c in s.chars() {
        let v = [u32::from(c)];
        crate::list::push_raw(hdr, v.as_ptr().cast(), 4);
    }
    hdr as i64
}

/// `str_from_utf8(b: List[byte]) -> str ! {utf8}` — the `e794ea7` border post
/// (wolf-lang#58), and the ONLY operation in the language that builds a
/// `str` out of arbitrary bytes (`List[byte]` since wolf-lang#236, wolf-lang#231;
/// `List[int]` before).
///
/// 0 = accepted, with the materialized pair through `out`; 1 = the
/// `utf8` row. It VALIDATES, and that is the whole reason it exists:
/// The runtime declines an unchecked bytes-to-str path because an
/// unchecked one is the forging hole — every other str-producing entry
/// here only ever narrows an ALREADY-valid `str` on code-point
/// boundaries, and a cast would have made "every `str` is valid UTF-8"
/// a hope instead of an invariant.
///
/// What "validates" means, precisely. The octets go through
/// `core::str::from_utf8`, which is the
/// same Rust `std::str` reference the whole module uses, so the
/// rejected set is exactly UTF-8's: a lone continuation byte, a
/// truncated multi-byte sequence, an overlong encoding, a surrogate
/// (U+D800..U+DFFF), and a scalar past U+10FFFF. A NUL byte is VALID
/// text and is accepted — wolf `str`s carry their length, so there is
/// no terminator to confuse.
///
/// Accepted bytes are copied into the ambient region, exactly like any
/// other materialization (see this module's design note): the result is
/// an ordinary owned `str`, borrowing nothing from the caller's list.
///
/// # Safety
///
/// `hdr` must be a live `List[byte]` header from
/// [`crate::list::__wolf_rt_list32_new`]; `out` must address 16 writable
/// bytes. A header of the wrong ELEMENT WIDTH is refused rather than
/// misread — compiled code cannot produce one (sema types the argument
/// `List[byte]`), and a direct FFI caller deserves an answer instead of
/// undefined behaviour: the same `utf8` answer, made before the decoder
/// ever sees a byte.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __wolf_rt_str_from_utf8(hdr: i64, out: i64) -> i64 {
    let Some(bytes) = (unsafe { crate::list::u8_elems(hdr) }) else {
        return 1;
    };
    match core::str::from_utf8(bytes) {
        Ok(s) => {
            unsafe { write_owned(out, s) };
            0
        }
        Err(_) => 1,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pair_of(s: &str) -> (i64, i64) {
        (s.as_ptr() as i64, s.len() as i64)
    }

    fn read_pair(out: &[i64; 2]) -> String {
        unsafe { view(out[0], out[1]).to_string() }
    }

    #[test]
    fn strbuf_builds_interpolations() {
        let b = __wolf_rt_strbuf_new();
        let (hp, hl) = pair_of("hello, ");
        let (np, nl) = pair_of("wolf");
        let mut out = [0i64; 2];
        unsafe {
            __wolf_rt_strbuf_str(b, hp, hl, 0);
            __wolf_rt_strbuf_str(b, np, nl, 0);
            __wolf_rt_strbuf_i64(b, 3, 0);
            __wolf_rt_strbuf_bool(b, 1, 0);
            __wolf_rt_strbuf_f64(b, 0.5, 0);
            __wolf_rt_strbuf_finish(b, out.as_mut_ptr() as i64);
        }
        assert_eq!(read_pair(&out), "hello, wolf3true0.5");
    }

    #[test]
    fn get_matches_the_checked_domain() {
        let (sp, sl) = pair_of("é wolf");
        let mut out = [0i64; 2];
        let o = out.as_mut_ptr() as i64;
        unsafe {
            assert_eq!(__wolf_rt_str_get(sp, sl, 0, 2, o), 1);
            assert_eq!(read_pair(&out), "é");
            assert_eq!(__wolf_rt_str_get(sp, sl, 0, 1, o), 0); // split code point
            assert_eq!(__wolf_rt_str_get(sp, sl, 3, 2, o), 0); // b < a
            assert_eq!(__wolf_rt_str_get(sp, sl, 0, 99, o), 0); // oob
        }
    }

    /// The short-needle fast path is a REPLACEMENT for `str::find`,
    /// so `core` is the oracle: every needle length across the
    /// threshold, both directions, hits and misses, the empty needle
    /// (`find("")` is 0 and `rfind("")` is the length — `[mem.str.empty]`,
    /// #56), a needle longer than its haystack, overlapping repeats,
    /// and multi-byte characters, where byte search is exact only
    /// because UTF-8 is self-synchronizing (wolf-lang#335). There was
    /// one `find` assertion in this file before this: a forward hit.
    #[test]
    fn the_short_needle_path_answers_exactly_as_core_does() {
        let haystacks = [
            "",
            "a",
            "aaaa",
            "the wolf runs",
            "GET /p?q=1 HTTP/1.1\r\nHost: x\r\n\r\n",
            "abababab",
            "géométrie et gestion",
            "\u{1f600}ab\u{1f600}",
        ];
        let needles = [
            "",
            "a",
            "b",
            "z",
            "\r\n",
            "ab",
            "aaa",
            "abab",
            "HTTP/",
            "runs",
            "é",
            "\u{1f600}",
            "the wolf runs and runs",
        ];
        for h in haystacks {
            for n in needles {
                assert_eq!(h.find(n), str_find(h, n, false), "find({h:?}, {n:?})");
                assert_eq!(h.rfind(n), str_find(h, n, true), "rfind({h:?}, {n:?})");
                assert_eq!(h.contains(n), str_find(h, n, false).is_some());
            }
        }
    }

    /// Through the ABI, both directions, since the shim is where the
    /// `rev` flag is read — and `rev = 1` had no test at all.
    #[test]
    fn the_find_shim_reads_its_direction_flag() {
        let (sp, sl) = pair_of("ab.cd.ef");
        let (np, nl) = pair_of(".");
        unsafe {
            assert_eq!(__wolf_rt_str_find(sp, sl, np, nl, 0), 2);
            assert_eq!(__wolf_rt_str_find(sp, sl, np, nl, 1), 5);
            let (mp, ml) = pair_of("!");
            assert_eq!(__wolf_rt_str_find(sp, sl, mp, ml, 0), -1);
            assert_eq!(__wolf_rt_str_find(sp, sl, mp, ml, 1), -1);
            assert_eq!(__wolf_rt_str_probe(sp, sl, np, nl, 2), 1);
            assert_eq!(__wolf_rt_str_probe(sp, sl, mp, ml, 2), 0);
        }
    }

    #[test]
    fn the_method_set_matches_std() {
        let (sp, sl) = pair_of("  the wolf runs  ");
        let mut out = [0i64; 2];
        let o = out.as_mut_ptr() as i64;
        unsafe {
            __wolf_rt_str_trim(sp, sl, 0, o);
            assert_eq!(read_pair(&out), "the wolf runs");
            let (np, nl) = pair_of("wolf");
            assert_eq!(__wolf_rt_str_find(sp, sl, np, nl, 0), 6);
            assert_eq!(__wolf_rt_str_probe(sp, sl, np, nl, 2), 1);
            let (ep, el) = pair_of("é");
            __wolf_rt_str_case(ep, el, 1, o);
            assert_eq!(read_pair(&out), "É");
            let (ap, al) = pair_of("ab");
            __wolf_rt_str_repeat(ap, al, 2, o);
            assert_eq!(read_pair(&out), "abab");
            let (wp, wl) = pair_of("a b  c");
            let hdr = __wolf_rt_str_split(wp, wl, 0, 0, 1);
            assert_eq!(crate::list::__wolf_rt_list_len(hdr), 3);
        }
    }

    /// The byte view IS the receiver's `{ptr, len}` pair, and the
    /// i-th byte is `*(ptr + i)` — that is the whole ABI compiled code
    /// relies on (`ptr.off` at stride 1 + `load.i8`), so it is pinned
    /// here the way `list.rs` pins the header offsets. Move the pair
    /// layout and this test is what tells you the lowering moved with
    /// it.
    #[test]
    fn byte_view_is_the_receiver_pair() {
        let s = "wolf é";
        let (sp, sl) = pair_of(s);
        assert_eq!(sl as usize, s.len(), "the view's length is the byte len");
        for i in 0..s.len() {
            let byte = unsafe { *((sp as *const u8).add(i)) };
            assert_eq!(byte, s.as_bytes()[i], "byte {i} through the view");
        }
        // The pair layout the out-slot ABI writes: ptr at +0, len at +8.
        let mut out = [0i64; 2];
        unsafe { write_pair(out.as_mut_ptr() as i64, sp, sl) };
        assert_eq!((out[0], out[1]), (sp, sl));
    }

    /// The whole zero-copy family hands back subslices of
    /// the RECEIVER's storage — one representation shared with the byte
    /// view, not a second one. Every pair below must point inside the
    /// receiver's bytes.
    #[test]
    fn zero_copy_results_share_the_receiver_storage() {
        let s = "  the wolf runs  ";
        let (sp, sl) = pair_of(s);
        let inside = |p: i64, l: i64| p >= sp && p + l <= sp + sl;
        let mut out = [0i64; 2];
        let o = out.as_mut_ptr() as i64;
        unsafe {
            __wolf_rt_str_trim(sp, sl, 0, o);
            assert!(inside(out[0], out[1]), "trim is a subslice");
            assert_eq!(__wolf_rt_str_get(sp, sl, 2, 5, o), 1);
            assert!(inside(out[0], out[1]), "get is a subslice");
            let (np, nl) = pair_of("  ");
            assert_eq!(__wolf_rt_str_strip(sp, sl, np, nl, 0, o), 1);
            assert!(inside(out[0], out[1]), "strip_prefix is a subslice");
            let hdr = __wolf_rt_str_split(sp, sl, 0, 0, 1);
            assert_eq!(crate::list::__wolf_rt_list_len(hdr), 3);
            let mut elem = [0i64; 2];
            for i in 0..3 {
                assert_eq!(
                    crate::list::__wolf_rt_list32_read(hdr, i, 16, elem.as_mut_ptr() as i64),
                    1
                );
                assert!(inside(elem[0], elem[1]), "split element {i} is a subslice");
            }
        }
    }

    /// The code-point test the COMPILER inlines is the
    /// one this runtime makes. `wolf_wir::lower`'s `str_boundary_ok`
    /// spells `off == len || (byte[off] & 0xC0) != 0x80`; that must be
    /// `str::is_char_boundary`, offset for offset, or `s[a..b]` and
    /// `s.get(a..b)` would stop trapping where they trap today.
    #[test]
    fn char_boundary_rule_is_the_two_bit_test() {
        for s in ["", "wolf", "héllo", "é€🐺x", "🐺"] {
            let b = s.as_bytes();
            for off in 0..=b.len() {
                // The compiled spelling: past-the-end is a boundary and
                // reads nothing; otherwise the two top bits decide.
                let inlined = b.get(off).is_none_or(|byte| (byte & 0xC0) != 0x80);
                assert_eq!(
                    inlined,
                    s.is_char_boundary(off),
                    "boundary rule at {off} of {s:?}"
                );
            }
        }
    }

    /// #17 (`[mem.str.chars]`; typed `a900b8c`): `chars()`
    /// yields the Unicode scalar values in string order as 4-byte
    /// `char` elements — pinned against Rust's own decoder — and each
    /// scalar's UTF-8 width, a pure function of its value, advances a
    /// byte cursor over exactly the offsets `is_char_boundary`
    /// accepts, summing to the byte length. That walk is the whole
    /// reason the primitive exists, and it survives the typing.
    #[test]
    fn chars_are_the_scalars_in_order() {
        for s in ["", "wolf", "héllo", "é€🐺x", "a中🐺"] {
            let (sp, sl) = pair_of(s);
            let hdr = unsafe { __wolf_rt_str_chars(sp, sl) };
            let elems = unsafe { crate::list::u32_elems(hdr) }.expect("a char list");
            let expect: Vec<u32> = s.chars().map(u32::from).collect();
            assert_eq!(elems, expect.as_slice(), "scalars of {s:?}");
            let mut off = 0usize;
            for &c in elems {
                off += match c {
                    0..=0x7F => 1,
                    0x80..=0x7FF => 2,
                    0x800..=0xFFFF => 3,
                    _ => 4,
                };
                assert!(
                    s.is_char_boundary(off),
                    "the width walk lands on a boundary at {off} of {s:?}"
                );
            }
            assert_eq!(off, s.len(), "the widths sum to the byte length");
        }
    }

    /// The other half: the inlined DOMAIN (`lo <=u hi
    /// <=u len`, then both endpoints on boundaries) accepts exactly
    /// what `__wolf_rt_str_get` accepts — `[mem.str.get]`'s "same
    /// domain" law, checked over every endpoint pair of a mixed-width
    /// string including the out-of-range and inverted ones.
    #[test]
    fn inline_domain_matches_the_shim() {
        let s = "é€🐺x";
        let (sp, sl) = pair_of(s);
        let bytes = s.as_bytes();
        let boundary = |off: i64| -> bool { off == sl || (bytes[off as usize] & 0xC0) != 0x80 };
        let mut out = [0i64; 2];
        let o = out.as_mut_ptr() as i64;
        for lo in -2i64..=sl + 2 {
            for hi in -2i64..=sl + 2 {
                // The compiled test, verbatim: two unsigned compares
                // (a negative endpoint is a very large unsigned one),
                // then the boundary probes — which are only reached
                // because the range half already holds.
                let in_range = (lo as u64) <= (hi as u64) && (hi as u64) <= (sl as u64);
                let inlined = in_range && boundary(lo) && boundary(hi);
                let shim = unsafe { __wolf_rt_str_get(sp, sl, lo, hi, o) } == 1;
                assert_eq!(inlined, shim, "domain at {lo}..{hi} of {s:?}");
                if shim {
                    // And the pair is the same arithmetic the lowering
                    // does: `ptr + lo`, `hi - lo`.
                    assert_eq!((out[0], out[1]), (sp + lo, hi - lo));
                }
            }
        }
    }

    #[test]
    fn ordering_is_byte_lexicographic() {
        let (ap, al) = pair_of("wolf");
        let (bp, bl) = pair_of("wolves");
        let (zp, zl) = pair_of("z");
        let (ep, el) = pair_of("é");
        unsafe {
            assert_eq!(__wolf_rt_str_cmp(ap, al, bp, bl), -1);
            assert_eq!(__wolf_rt_str_cmp(zp, zl, ep, el), -1); // "z" < "é"
            assert_eq!(__wolf_rt_str_eq(ap, al, ap, al), 1);
        }
    }

    /// Build a `List[byte]` of the given octets, pushed one at a time
    /// (the shape compiled code builds; `from_bytes` is the producers').
    fn byte_list(values: &[u8]) -> i64 {
        let hdr = crate::list::new_list(1);
        for v in values {
            crate::list::push_raw(hdr, core::ptr::from_ref(v), 1);
        }
        hdr as i64
    }

    /// A `List[int]` — the WRONG width for the border post since wolf-lang#236
    /// typed it `List[byte]`; the one refusal an FFI caller can earn
    /// that typed code cannot.
    fn int_list(values: &[i64]) -> i64 {
        let hdr = crate::list::new_list(8);
        for &v in values {
            let cell = [v];
            crate::list::push_raw(hdr, cell.as_ptr().cast(), 8);
        }
        hdr as i64
    }

    fn from_utf8(values: &[u8]) -> Result<String, ()> {
        let hdr = byte_list(values);
        let mut out = [0i64; 2];
        let rc = unsafe { __wolf_rt_str_from_utf8(hdr, out.as_mut_ptr() as i64) };
        if rc == 0 {
            Ok(read_pair(&out))
        } else {
            Err(())
        }
    }

    /// `e794ea7` target 2 (#58): the border post ACCEPTS text and REFUSES
    /// everything UTF-8 refuses — and refuses it as a return code the
    /// caller turns into the `utf8` row, never as a trap. These are the
    /// ugly inputs by name, because "it validates" is a claim and this
    /// is the evidence.
    #[test]
    fn from_utf8_accepts_text_and_refuses_the_ugly_inputs() {
        // Accepted: ASCII, multi-byte, astral, empty, and — deliberately
        // — a string carrying an interior NUL. A wolf `str` is
        // {ptr, len}: there is no terminator for a NUL to end.
        assert_eq!(from_utf8(&[]), Ok(String::new()));
        assert_eq!(from_utf8(&[119, 111, 108, 102]), Ok("wolf".to_string()));
        assert_eq!(from_utf8(&[0xC3, 0xA9]), Ok("é".to_string())); // U+00E9
        assert_eq!(from_utf8(&[0xE2, 0x82, 0xAC]), Ok("€".to_string())); // U+20AC
        assert_eq!(
            from_utf8(&[0xF0, 0x9F, 0x90, 0xBA]),
            Ok("🐺".to_string()) // U+1F43A, four bytes
        );
        let nul = from_utf8(&[119, 0, 102]).expect("a NUL is valid text");
        assert_eq!(nul.len(), 3);
        assert_eq!(nul.as_bytes()[1], 0);

        // Refused, one named failure mode at a time.
        assert!(from_utf8(&[0x80]).is_err(), "a lone continuation byte");
        assert!(from_utf8(&[0xBF, 0xBF]).is_err(), "continuations only");
        assert!(from_utf8(&[0xE2, 0x82]).is_err(), "a truncated sequence");
        assert!(
            from_utf8(&[0xF0, 0x9F, 0x90]).is_err(),
            "a truncated 4-byte sequence"
        );
        assert!(
            from_utf8(&[0xC0, 0xAF]).is_err(),
            "an overlong encoding of '/'"
        );
        assert!(
            from_utf8(&[0xE0, 0x80, 0xAF]).is_err(),
            "a 3-byte overlong form"
        );
        assert!(
            from_utf8(&[0xED, 0xA0, 0x80]).is_err(),
            "a surrogate (U+D800)"
        );
        assert!(
            from_utf8(&[0xF4, 0x90, 0x80, 0x80]).is_err(),
            "a scalar past U+10FFFF"
        );
        assert!(from_utf8(&[0xFE]).is_err(), "a byte UTF-8 never uses");

        // And a list that is not a `List[byte]` at all (wolf-lang#236): typed
        // code cannot build one, an FFI caller can, and the answer is
        // the same `utf8` code — even when every element is in range.
        let mut out = [0i64; 2];
        assert_eq!(
            unsafe {
                __wolf_rt_str_from_utf8(int_list(&[119, 111, 108, 102]), out.as_mut_ptr() as i64)
            },
            1,
            "an 8-byte-element list is not a byte list"
        );
    }

    // ------------------------------- the separator set (`27cdb14`, #95) ---

    /// `[mem.str.ws]`'s twenty-five scalars, written out. This list is
    /// the CLAUSE, not a copy of one: the spec freezes the set at v1,
    /// so it is spelled here as data and every other spelling in the
    /// tree is checked against it.
    const WHITE_SPACE: [char; 25] = [
        '\u{0009}', '\u{000A}', '\u{000B}', '\u{000C}', '\u{000D}', '\u{0020}', '\u{0085}',
        '\u{00A0}', '\u{1680}', '\u{2000}', '\u{2001}', '\u{2002}', '\u{2003}', '\u{2004}',
        '\u{2005}', '\u{2006}', '\u{2007}', '\u{2008}', '\u{2009}', '\u{200A}', '\u{2028}',
        '\u{2029}', '\u{202F}', '\u{205F}', '\u{3000}',
    ];

    /// `ws_at` decides EXACTLY `[mem.str.ws]`'s set, over every scalar
    /// there is — not a sample, because a decision tree over lead bytes
    /// is precisely the shape whose bugs hide in one unvisited branch.
    /// The width it reports is the scalar's UTF-8 width, which is what
    /// keeps the skip loop landing on code-point boundaries.
    #[test]
    fn ws_at_is_the_twenty_five_scalars() {
        let mut seen = Vec::new();
        for c in 0u32..=0x10FFFF {
            let Some(ch) = char::from_u32(c) else {
                continue;
            };
            let mut buf = [0u8; 4];
            let want = WHITE_SPACE.contains(&ch);
            let wide = ch.encode_utf8(&mut buf).len();
            let got = ws_at(&buf[..wide]);
            assert_eq!(got.is_some(), want, "ws_at on U+{c:04X}");
            if want {
                assert_eq!(got, Some(wide), "width of U+{c:04X}");
                seen.push(ch);
            }
        }
        assert_eq!(seen, WHITE_SPACE, "the set, in order");
    }

    /// No continuation byte is ever a separator START. This is the
    /// invariant the word walk leans on when it steps one byte at a
    /// time through a word: if a `10xxxxxx` byte could answer "yes",
    /// the walk would open a field in the middle of a code point and
    /// hand back a `str` `[mem.str.get]` would have refused.
    #[test]
    fn no_continuation_byte_starts_a_separator() {
        for b in 0x80u8..=0xBF {
            assert_eq!(ws_at(&[b, 0x80, 0x80]), None, "continuation {b:#04x}");
        }
    }

    /// The compiled spelling, transcribed. `wolf_wir::lower`'s
    /// `ws_at_inline` emits this decision tree as WIR — every byte
    /// through `zext` into an `i64`, so the compares below are on
    /// `i64`s in 0..=255 and the unsigned ones are `icmp.ule` — and it
    /// is a SECOND implementation of `[mem.str.ws]`, which means the
    /// clause has two spellings that can disagree. The next test is
    /// what stops them, exactly as `inline_domain_matches_the_shim`
    /// stops `[mem.str.get]`'s two spellings.
    fn ws_inline(b: &[u8]) -> Option<usize> {
        // U+2000..U+200A (bits 0..10), U+2028, U+2029 (40, 41), U+202F
        // (47), as one mask over `cp - 0x2000` — the `iconst.i64
        // 144036023240703` in the dump.
        const E2_MASK: i64 = (1 << 47) | (1 << 41) | (1 << 40) | 0x7FF;
        let b0 = i64::from(*b.first()?);
        if b0 < 0x80 {
            // `icmp.eq b0, 32`, then `isub.wrap b0, 9` + `icmp.ule 4`.
            let ws = b0 == 0x20 || (b0.wrapping_sub(9) as u64) <= 4;
            return ws.then_some(1);
        }
        if b0 == 0xC2 {
            let b1 = i64::from(*b.get(1)?);
            return (b1 == 0x85 || b1 == 0xA0).then_some(2);
        }
        // `isub.wrap b0, 0xE1` + `icmp.ule 2` — the only other lead
        // bytes that can begin a separator.
        if (b0.wrapping_sub(0xE1) as u64) > 2 {
            return None;
        }
        let b1 = i64::from(*b.get(1)?);
        let b2 = i64::from(*b.get(2)?);
        let cp = ((b0 & 0x0F) << 12) | ((b1 & 0x3F) << 6) | (b2 & 0x3F);
        let off = cp.wrapping_sub(0x2000);
        let hit = if (off as u64) <= 0x2F {
            (E2_MASK >> off) & 1 != 0
        } else {
            cp == 0x1680 || cp == 0x3000 || cp == 0x205F
        };
        hit.then_some(3)
    }

    /// The COMPILED predicate and the runtime one answer the same
    /// question, over every scalar there is. A decision tree over lead
    /// bytes is precisely the shape whose bugs hide in one unvisited
    /// branch, and the two trees are written differently on purpose —
    /// the runtime matches on bytes, the compiled one decodes to the
    /// scalar — so agreeing here is evidence rather than tautology.
    #[test]
    fn ws_inline_matches_the_shim() {
        for c in 0u32..=0x10FFFF {
            let Some(ch) = char::from_u32(c) else {
                continue;
            };
            let mut buf = [0u8; 4];
            let wide = ch.encode_utf8(&mut buf).len();
            assert_eq!(
                ws_inline(&buf[..wide]),
                ws_at(&buf[..wide]),
                "the two spellings of [mem.str.ws] at U+{c:04X}"
            );
        }
        // And over EVERY first byte — including the continuation bytes
        // and the lead bytes UTF-8 never uses — with the trailing two
        // ranging over the continuation range. That range is the whole
        // domain, and stating it is the point: the compiled tree reads
        // `base[i+1]`/`base[i+2]` only after the lead byte has promised
        // they exist, and it MASKS them with 0x3F to decode, so
        // `E1 9A 00` (which the runtime's byte match rejects and the
        // decode accepts as U+1680) is a real disagreement on an input
        // no `str` can hold. Widening this loop past 0x80..=0xBF would
        // be asserting something neither spelling promises.
        for b0 in 0u8..=255 {
            for b1 in 0x80u8..=0xBF {
                for b2 in [0x80u8, 0x8A, 0x8B, 0x9F, 0xA8, 0xA9, 0xAF, 0xB0, 0xBF] {
                    let raw = [b0, b1, b2];
                    assert_eq!(
                        ws_inline(&raw),
                        ws_at(&raw),
                        "the two spellings on {raw:02X?}"
                    );
                }
            }
        }
    }

    /// The set is FROZEN at v1, and the host library is not the
    /// authority — but a drift between them is a REVIEW EVENT, so it is
    /// checked. If this fails, Unicode (or Rust's table) changed: decide
    /// deliberately whether `[mem.str.ws]` moves, and change the clause
    /// first if it does.
    #[test]
    fn the_frozen_set_still_matches_the_host_table() {
        let host: Vec<char> = (0u32..=0x10FFFF)
            .filter_map(char::from_u32)
            .filter(|c| c.is_whitespace())
            .collect();
        assert_eq!(
            host, WHITE_SPACE,
            "the host's White_Space table drifted from [mem.str.ws]"
        );
    }

    /// `[mem.str.words]`, `[mem.str.lines]`, `[mem.str.split]` on the
    /// inputs that decide them. These are the ugly ones by name — the
    /// happy path was never in doubt and never told anyone anything.
    #[test]
    fn the_walks_answer_the_clause_on_the_ugly_inputs() {
        let w = |s: &str| words_of(s).join("|");
        // Empty, and only-separators: no words at all.
        assert_eq!(w(""), "");
        assert_eq!(w("   "), "");
        assert_eq!(w("\t\r\n"), "");
        assert_eq!(w("\u{a0}\u{3000}"), "");
        // Leading, trailing, and RUNS collapse to one boundary each.
        assert_eq!(w(" a "), "a");
        assert_eq!(w("a  b"), "a|b");
        assert_eq!(w("\t\ta\r\n\r\nb\t"), "a|b");
        // Every non-ASCII separator, and the width handling behind it.
        assert_eq!(w("a\u{a0}b"), "a|b");
        assert_eq!(w("a\u{85}b"), "a|b");
        assert_eq!(w("a\u{1680}b"), "a|b");
        assert_eq!(w("a\u{2028}b\u{2029}c"), "a|b|c");
        assert_eq!(w("a\u{202f}b\u{205f}c"), "a|b|c");
        assert_eq!(w("a\u{3000}b"), "a|b");
        assert_eq!(w("  \u{2000}\u{2001}x  "), "x");
        // A non-separator multi-byte scalar stays INSIDE its word — the
        // one-byte step through a word must not split it.
        assert_eq!(w(" é€🐺 "), "é€🐺");
        assert_eq!(w("é\u{a0}🐺"), "é|🐺");
        // A word is never empty, which is the whole point of the ruling.
        for s in ["", "  ", " a ", "a  b", "\u{3000}a\u{3000}"] {
            assert!(words_of(s).iter().all(|p| !p.is_empty()), "words of {s:?}");
        }

        let l = |s: &str| lines_of(s).join("|");
        assert_eq!(l(""), "");
        assert_eq!(
            lines_of(""),
            Vec::<&str>::new(),
            "an empty str has no lines"
        );
        assert_eq!(l("a"), "a");
        assert_eq!(l("a\n"), "a");
        assert_eq!(lines_of("a\n").len(), 1, "a trailing LF opens no line");
        assert_eq!(l("\n"), "");
        assert_eq!(lines_of("\n").len(), 1, "one LF is one empty line");
        assert_eq!(l("a\n\nb"), "a||b");
        assert_eq!(l("a\r\nb\r\n"), "a|b");
        assert_eq!(l("\r\n"), "");
        // A CR with no LF after it is TEXT, not a terminator.
        assert_eq!(l("a\r"), "a\r");
        assert_eq!(l("a\rb"), "a\rb");
        // The Unicode line separators are separators for `words` and
        // NOT terminators here — the two clauses disagree on purpose.
        assert_eq!(lines_of("a\u{2028}b").len(), 1);
        assert_eq!(lines_of("a\u{85}b").len(), 1);
    }

    /// `[mem.str.split]`'s identity: `split(sep)` yields exactly
    /// `count(sep) + 1` fields, for EVERY receiver and separator —
    /// including the empty one, where `[mem.str.empty]`'s 0 and the one
    /// whole-string field are the same rule rather than an exception.
    #[test]
    fn split_yields_count_plus_one_fields() {
        let cases = [
            ("", ""),
            ("", ","),
            (",", ","),
            (",,", ","),
            (",a,,b,", ","),
            ("abab", "ab"),
            ("aaa", "aa"),
            ("xabax", "ab"),
            ("wolf", ","),
            ("a\r\nb", "\r\n"),
            ("é€🐺", "€"),
            ("hello", ""),
        ];
        for (s, sep) in cases {
            let (sp, sl) = pair_of(s);
            let (np, nl) = pair_of(sep);
            unsafe {
                let hdr = __wolf_rt_str_split(sp, sl, np, nl, 0);
                let fields = crate::list::__wolf_rt_list_len(hdr);
                let count = __wolf_rt_str_count(sp, sl, np, nl);
                assert_eq!(fields, count + 1, "split({s:?}, {sep:?}) field count");
            }
        }
    }

    /// The materializing shim answers the same walks the clause defines
    /// — the fallback and the hot path are one definition.
    #[test]
    fn the_split_shim_rides_the_clause_walks() {
        let s = "  the\u{a0}quick\r\nbrown  ";
        let (sp, sl) = pair_of(s);
        let z = 0i64;
        for (mode, want) in [(1i64, words_of(s)), (2, lines_of(s))] {
            let hdr = unsafe { __wolf_rt_str_split(sp, sl, sp, z, mode) };
            assert_eq!(
                unsafe { crate::list::__wolf_rt_list_len(hdr) },
                want.len() as i64,
                "mode {mode} element count"
            );
            let mut elem = [0i64; 2];
            for (i, w) in want.iter().enumerate() {
                unsafe {
                    crate::list::__wolf_rt_list32_read(hdr, i as i64, 16, elem.as_mut_ptr() as i64);
                    assert_eq!(&view(elem[0], elem[1]), w, "mode {mode} element {i}");
                }
                // And it is a VIEW: inside the receiver's own storage.
                assert!(elem[0] >= sp && elem[0] + elem[1] <= sp + sl);
            }
        }
    }

    /// `trim` moved off `str::trim` onto [`ws_at`] so one frozen set
    /// serves the whole family; the answers must not have moved with it.
    /// wolf-lang#269 (wolf-lang#263): the parse behind `to_int`, row for row
    /// with the reference interpreter's `str::parse` grammar over a
    /// `[mem.str.ws]` trim — a magnitude outside `i64` included, which
    /// is the row here and not a wider integer. That was the one place
    /// the two parted (wolf-interp#69) and it kept the input out of the
    /// corpus; lupin 0.1.28 fixed it, r12 moved the input into
    /// `corpus/strings/to_int.lu`, and the three rows stay here because
    /// this is the only test that reaches the shim directly.
    #[test]
    fn to_int_parses_trimmed_decimal_i64_or_rows() {
        let ok: &[(&str, i64)] = &[
            ("42", 42),
            ("  7  ", 7),
            ("\t\n 12 \r\n", 12),
            ("\u{a0}12\u{2003}", 12),
            ("-13", -13),
            ("+5", 5),
            ("007", 7),
            ("0", 0),
            ("9223372036854775807", i64::MAX),
            ("-9223372036854775808", i64::MIN),
        ];
        let row: &[&str] = &[
            "",
            "   ",
            "-",
            "+",
            "+-3",
            "- 3",
            "4 2",
            "1_000",
            "0x10",
            "3.5",
            "four",
            "12a",
            "\u{663}",
            "9223372036854775808",
            "-9223372036854775809",
            "99999999999999999999",
        ];
        let mut out = [0i64; 1];
        let o = out.as_mut_ptr() as i64;
        for (text, want) in ok {
            let (sp, sl) = pair_of(text);
            out[0] = -1;
            assert_eq!(unsafe { __wolf_rt_str_to_int(sp, sl, o) }, 0, "{text:?}");
            assert_eq!(out[0], *want, "{text:?}");
        }
        for text in row {
            let (sp, sl) = pair_of(text);
            assert_eq!(unsafe { __wolf_rt_str_to_int(sp, sl, o) }, 1, "{text:?}");
        }
        // The empty pair — a `sp` nothing should read through.
        assert_eq!(unsafe { __wolf_rt_str_to_int(0, 0, o) }, 1);
    }

    #[test]
    fn trim_uses_the_frozen_set() {
        let mut out = [0i64; 2];
        let o = out.as_mut_ptr() as i64;
        for s in [
            "",
            "   ",
            "  the wolf  ",
            "\u{a0}\u{2000}x\u{3000}\u{202f}",
            "\u{85}",
            "é",
            " é ",
            "\u{a0}",
            "no-space",
            "\t\r\n mixed \u{205f}",
        ] {
            let (sp, sl) = pair_of(s);
            for (mode, want) in [(0i64, s.trim()), (1, s.trim_start()), (2, s.trim_end())] {
                unsafe { __wolf_rt_str_trim(sp, sl, mode, o) };
                assert_eq!(read_pair(&out), want, "trim mode {mode} of {s:?}");
                if !s.is_empty() {
                    assert!(out[0] >= sp && out[0] + out[1] <= sp + sl, "a subslice");
                }
            }
        }
    }

    /// The accepted bytes are OWNED: they land in the ambient region,
    /// not in the caller's list buffer. A `str` that borrowed a mutable
    /// `List` would be exactly the forging hole this primitive exists to
    /// close — the list could be written after the check.
    #[test]
    fn from_utf8_materializes_into_the_ambient_region() {
        let hdr = byte_list(&[119, 111, 108, 102]);
        let mut out = [0i64; 2];
        let rc = unsafe { __wolf_rt_str_from_utf8(hdr, out.as_mut_ptr() as i64) };
        assert_eq!(rc, 0);
        assert_eq!(read_pair(&out), "wolf");
        // Overwrite the source list; the str must not move with it.
        let poison = [0x80u8];
        assert_eq!(
            unsafe { crate::list::__wolf_rt_list32_write(hdr, 0, 1, poison.as_ptr() as i64) },
            1
        );
        assert_eq!(read_pair(&out), "wolf", "the str owns its bytes");
    }

    // ------------------------------------ wolf-lang#649 (wolf-lang#635, #421) --
    //
    // The root arena's witnesses. The first is the lock itself: an
    // allocation on the common path must not wait for the arena's
    // shared state. It holds `AMBIENT` — the one mutex trunk takes on
    // EVERY allocation — while a warmed thread allocates; at trunk the
    // thread blocks and the deadline fires (red), and with per-thread
    // windows it finishes without touching the lock. The rest are the
    // memory-safety half: what a thread allocated stays its bytes on
    // every thread and after the thread is gone, and no two threads
    // are ever handed overlapping bytes.

    /// The common path takes no shared lock: a thread that has
    /// allocated once makes 100 sixteen-byte allocations (1,600 bytes,
    /// inside any window it can hold — a parked tail is at least
    /// 4 KiB) while another thread holds the arena's mutex.
    #[test]
    fn the_common_path_takes_no_shared_lock() {
        use std::sync::mpsc;
        let (warm_tx, warm_rx) = mpsc::channel::<()>();
        let (go_tx, go_rx) = mpsc::channel::<()>();
        let (done_tx, done_rx) = mpsc::channel::<usize>();
        let t = std::thread::spawn(move || {
            // Warm: the first allocation may take the lock (a refill).
            let _ = ambient_alloc(16);
            warm_tx.send(()).unwrap();
            go_rx.recv().unwrap();
            let mut sum = 0usize;
            for _ in 0..100 {
                sum = sum.wrapping_add(ambient_alloc(16) as usize);
            }
            done_tx.send(sum).unwrap();
        });
        warm_rx.recv().unwrap();
        let held = AMBIENT.lock().unwrap_or_else(|p| p.into_inner());
        go_tx.send(()).unwrap();
        let r = done_rx.recv_timeout(std::time::Duration::from_secs(5));
        drop(held);
        t.join().unwrap();
        assert!(
            r.is_ok(),
            "100 small allocations waited on the root arena's lock: every allocation takes it"
        );
    }

    /// Bytes a thread allocated are still its bytes after the thread
    /// has exited and other threads have allocated since: the root
    /// arena never frees, so a dead thread's window must not either.
    #[test]
    fn a_dead_threads_strings_outlive_it() {
        let mut made: Vec<(usize, usize, u8)> = Vec::new();
        for round in 0..4u8 {
            let hs: Vec<_> = (0..8u8)
                .map(|t| {
                    std::thread::spawn(move || {
                        let tag = round.wrapping_mul(31).wrapping_add(t);
                        (0..500)
                            .map(|i| {
                                let len = 1 + (i * 7 + usize::from(t)) % 300;
                                let p = ambient_alloc(len);
                                unsafe { core::ptr::write_bytes(p, tag, len) };
                                (p as usize, len, tag)
                            })
                            .collect::<Vec<_>>()
                    })
                })
                .collect();
            for h in hs {
                made.extend(h.join().unwrap());
            }
        }
        // Churn on fresh threads after every writer is gone.
        let hs: Vec<_> = (0..8)
            .map(|_| {
                std::thread::spawn(|| {
                    for i in 0..2000 {
                        let len = 1 + i % 500;
                        let p = ambient_alloc(len);
                        unsafe { core::ptr::write_bytes(p, 0xEE, len) };
                    }
                })
            })
            .collect();
        for h in hs {
            h.join().unwrap();
        }
        for &(p, len, tag) in &made {
            let b = unsafe { core::slice::from_raw_parts(p as *const u8, len) };
            assert!(
                b.iter().all(|&x| x == tag),
                "an allocation of {len} bytes at {p:#x} lost its bytes after its thread exited"
            );
        }
    }

    /// No two allocations overlap, whichever threads made them, and
    /// every one is 16-aligned — under contention (8 threads at once).
    #[test]
    fn concurrent_allocations_never_overlap() {
        let hs: Vec<_> = (0..8usize)
            .map(|t| {
                std::thread::spawn(move || {
                    (0..4000usize)
                        .map(|i| {
                            let len = 1 + (i * 13 + t) % 700;
                            let len = if i % 997 == 0 { 40_000 } else { len };
                            (ambient_alloc(len) as usize, len)
                        })
                        .collect::<Vec<_>>()
                })
            })
            .collect();
        let mut all: Vec<(usize, usize)> = hs.into_iter().flat_map(|h| h.join().unwrap()).collect();
        all.sort_unstable();
        for w in all.windows(2) {
            assert_eq!(w[0].0 % ALIGN, 0, "unaligned allocation");
            assert!(
                w[0].0 + w[0].1 <= w[1].0,
                "allocations overlap: {:#x}+{} and {:#x}",
                w[0].0,
                w[0].1,
                w[1].0
            );
        }
    }
}
