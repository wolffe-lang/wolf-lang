//! The task layer (s32) — scoped spawn onto a work-stealing pool of
//! plain OS threads with pooled, lazily-committed native stacks.
//!
//! # The model (report 03 §"Wolf's answer" made code)
//!
//! Tasks are closures run to completion on worker threads. C calls
//! are plain calls, the kernel preempts, and nothing leaks by
//! construction: the ONLY spawn is scoped, and scope exit joins
//! every child (`[conc.task.join]`). There are no green threads, no
//! stackless tier, no async/await, and none of the machinery green
//! threads drag in: the entire Go non-cooperative-preemption apparatus
//! — safe-point loops, signal preemption, conservative frame scanning
//! (`refs/repos/go-proposals/design/24543-non-cooperative-preemption.md`)
//! — is deliberately absent, the road not taken (report 03 §"Needs
//! work" 1). Stacks never move, so FFI pointers into stack memory are
//! legal exactly as in C (contrast Go's register-calling and
//! cgo-pointer rules, `40724-register-calling.md` /
//! `12416-cgo-pointers.md` — the whole reason the runtime rejected green
//! threads).
//!
//! Blocking discipline: runtime-owned blocking primitives route
//! through [`pool::blocking`], which drives blocking compensation
//! (Target 6). **Raw FFI that blocks is invisible to compensation** —
//! a C call that sleeps holds its worker and the pool cannot tell;
//! the stdlib rule (`bcbae98`/`5be3dd2`) is that all std blocking routes through
//! runtime-owned primitives, and `[conc.cancel.c]` already promises C
//! frames are never unwound or interrupted.
//!
//! Every scheduling decision routes through the hooks.rs seam
//! (Target 7; the `9c337ba` Phase A doc gates this sprint's merge — see
//! hooks.rs for exactly how much of X12 lands here), and all runtime
//! nondeterminism draws from the seam's seeded PRNG.
//!
//! # The symbol contract (codegen-facing, frozen like the trap contract)
//!
//! Compiled wolf code drives the s32 task layer through five entry
//! points (`f0da6e6` adds the channel/select family in chan.rs —
//! `__wolf_rt_chan_new/clone/free/send/send_region/recv/close`,
//! `__wolf_rt_select` — and the `when` family in when.rs —
//! `__wolf_rt_sync_new/free/payload`,
//! `__wolf_rt_when_acquire/release`; `b918bad` adds the proc family in
//! proc.rs — `__wolf_rt_proc_spawn/self/monitor/link/kill/cancel`,
//! `__wolf_rt_region_adopt` — frozen the same way, ahead of
//! consumption):
//!
//! - [`__wolf_rt_scope_new`] — open a scope; the returned handle IS
//!   the language's scope value (scope handles are values; the
//!   checker keeps them inside their region, the runtime object is
//!   the capability).
//! - [`__wolf_rt_scope_spawn`] — schedule `entry(env)` under the
//!   scope. `env` crosses by `move`: ownership transfers to the
//!   task; the region checker proved the move statically.
//! - [`__wolf_rt_scope_join_free`] — scope exit: join all children,
//!   free the scope, return 0 or the first failure's error tag (the
//!   re-raise of `[conc.task.fail]`; codegen branches into the `?`
//!   error path on nonzero).
//! - [`__wolf_rt_task_checkpoint`] — the explicit `checkpoint()`
//!   cancel poll (`[conc.cancel.points]`).
//! - [`__wolf_rt_region_transfer`] — a region value crossing a spawn
//!   boundary (`sync.transfer`'s runtime half; v0 identity, the seam
//!   where the checked profile retags and `9c337ba` records).
//!
//! WIR does not lower `scope`/`spawn`/`channel`/`select`/`when` yet
//! (typecheck refuses all concurrency constructs with the
//! "concurrency typing (c05)" NotYet, closures included; the conc
//! corpus tier sits at `phase: resolve`), so nothing emits calls to
//! any of these symbols yet — the surfaces are frozen here first,
//! exactly as the trap contract was frozen before `0a68e8c` consumed it
//! fully.
//!
//! The pool, proc registry and pooled stack store remain lazy. On
//! Linux/macOS the guard reporter alone is installed before user main
//! (wolf-lang#869, [conf.trap.stack]), with one alternate stack when the caller
//! did not already provide one; it starts no worker or background thread.

mod chan;
mod conc_abi;
mod deque;
#[cfg(any(test, feature = "sched-test"))]
pub mod det;
mod hooks;
mod leave;
mod parked;
mod pool;
mod proc;
mod scope;
// The stack plumbing is the ONE per-OS module of the task layer:
// pooled mmap spans + the SIGSEGV/SIGBUS guard reporter on unix,
// the kernel's own reserve-and-guard thread stacks + a vectored
// exception handler on windows (wolf-lang#218). Same surface either side:
// `reserve_size`, `set_fault_label`, `install_overflow_handler`.
#[cfg(unix)]
mod stack;
#[cfg(windows)]
#[path = "stack_win.rs"]
mod stack;
mod when;

pub use chan::{
    __wolf_rt_chan_clone, __wolf_rt_chan_close, __wolf_rt_chan_free, __wolf_rt_chan_new,
    __wolf_rt_chan_recv, __wolf_rt_chan_send, __wolf_rt_chan_send_region, __wolf_rt_select, Arm,
    Chan, ChanErr, Selected, WolfSelectArm, select, select_verdict, select_with,
};
pub use conc_abi::{
    __wolf_rt_proc_spawn_outcome, __wolf_rt_scope_env_copy, __wolf_rt_sync_get, __wolf_rt_sync_set,
    __wolf_rt_task_killed, CANCEL_TAG,
};
pub use hooks::{ChanPhase, SchedEvent, SchedRng, kind_code, seed_spec};
// The reactor (crate::reactor, `bcbae98`) and signal (`d99d81a`) compose with
// the task layer through these crate-internal seams: the one
// sched_point site rule and the kill-teardown discipline hold there
// too.
pub(crate) use hooks::det_in_domain;
pub(crate) use hooks::sched_point;
#[cfg(test)]
pub(crate) use hooks::test_hook;
pub(crate) use leave::{leave_if_killed, sleep_unless_killed};
pub(crate) use parked::{Wake, park_on};
pub(crate) use pool::compensated;
pub(crate) use pool::kill_teardown_check;
// wolf-lang#803 (`[os.proc.fork]`): the fork's rule and its hold.
#[cfg(unix)]
pub(crate) use pool::{backoff, fork_child, fork_hold, fork_release, on_worker};
#[cfg(unix)]
pub(crate) use scope::live_tasks;
// wolf-lang#789 (#783, #784): the stack guard's choice for a SENT fault signal.
pub use pool::{Body, SendPtr, TaskCtx, blocking, counters, current_scope, initialized};
#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
pub(crate) use proc::start_root_guard;
pub use proc::{
    __wolf_rt_proc_cancel, __wolf_rt_proc_join, __wolf_rt_proc_kill, __wolf_rt_proc_link,
    __wolf_rt_proc_monitor, __wolf_rt_proc_owe, __wolf_rt_proc_self, __wolf_rt_proc_spawn,
    __wolf_rt_region_adopt, ProcErr, ProcExit, ProcOutcome, ROOT_DEATH_EXIT, ROOT_DOMAIN,
    RestartPolicy, Supervised, TRAP_ERROR_TAG, cancel, current_proc, join, kill, ledger_live, link,
    monitor, owe, proc_ledger, set_trap_exit, spawn_proc, supervise, with_handler,
};
pub use scope::{ExitReason, ScopeInner, TaskState, dump};
#[cfg(unix)]
pub(crate) use stack::{ignored_sent_faults, note_self_send, reinstall_after_exec, set_sent_fault};
// wolf-lang#1009 (#975): the action query reads the program's choice behind the guard.
#[cfg(unix)]
pub(crate) use stack::{guard_holds, sent_fault_ignored};
pub use when::{
    __wolf_rt_sync_free, __wolf_rt_sync_new, __wolf_rt_sync_payload, __wolf_rt_when_acquire,
    __wolf_rt_when_release, SyncCell, WhenErr, when, when_acquire, when_release,
};

use std::sync::Arc;

/// Open a scope, run `f` with its handle, join at exit
/// (`[conc.task.join]`), re-raise the first failure
/// (`[conc.task.fail]`). The Rust scaffolding twin of the compiled
/// `scope { }` lowering; tests and later crate-internal users
/// (`f0da6e6`–`bcbae98`) drive the runtime through it.
pub fn scope<R>(name: &str, f: impl FnOnce(&ScopeHandle) -> R) -> Result<R, ExitReason> {
    let inner = ScopeInner::new(name, current_scope().as_ref());
    let handle = ScopeHandle {
        inner: inner.clone(),
    };
    let r = pool::with_scope(&inner, || f(&handle));
    match inner.join() {
        None => Ok(r),
        Some(reason) => Err(reason),
    }
}

/// A scope handle — the capability value. `Clone` hands the
/// capability to callees, never lifetime beyond the region (the
/// checker's law on the wolf side; on the Rust side the `Arc` keeps
/// the object alive but `scope()` still joins before returning).
#[derive(Clone)]
pub struct ScopeHandle {
    inner: Arc<ScopeInner>,
}

impl ScopeHandle {
    /// Spawn a named task into this scope — the only spawn.
    pub fn spawn(&self, name: &str, body: impl FnOnce(&TaskCtx) -> ExitReason + Send + 'static) {
        pool::spawn_task(&self.inner, name, Body::Rust(Box::new(body)));
    }

    /// The runtime scope object (`f0da6e6`+ primitives hang off it).
    pub fn inner(&self) -> &Arc<ScopeInner> {
        &self.inner
    }
}

/// A runtime-owned gate: tasks block in [`Gate::wait`] until
/// [`Gate::open`]. Predates the `f0da6e6` channel layer as the v0 blocking
/// point; kept as the dependency-free primitive the pool/cancellation
/// tests block through.
pub struct Gate {
    state: std::sync::Mutex<bool>,
    cv: std::sync::Condvar,
}

impl Default for Gate {
    fn default() -> Self {
        Gate::new()
    }
}

impl Gate {
    pub fn new() -> Gate {
        Gate {
            state: std::sync::Mutex::new(false),
            cv: std::sync::Condvar::new(),
        }
    }

    /// Open the gate; all waiters return `true`.
    pub fn open(&self) {
        *self.state.lock().unwrap() = true;
        self.cv.notify_all();
    }

    /// Block (with compensation) until open — or until the task's
    /// scope is cancelled, returning `false` (`[conc.cancel.points]`:
    /// cancellation surfaces as a value at the blocking point).
    pub fn wait(&self, ctx: &TaskCtx) -> bool {
        let opened = blocking(|| {
            // wolf-lang#716: `open` or a cancellation (through the parked
            // registry) ends the wait; no poll timer outside det.
            let poll = hooks::det_in_domain();
            let _parked = (!poll).then(|| parked::park_on(self));
            let mut opened = self.state.lock().unwrap();
            loop {
                if *opened {
                    return true;
                }
                if ctx.is_cancelled() {
                    return false;
                }
                opened = if poll {
                    self.cv
                        .wait_timeout(opened, std::time::Duration::from_millis(5))
                        .unwrap()
                        .0
                } else {
                    self.cv.wait(opened).unwrap()
                };
            }
        });
        if !opened {
            // Kill teardown (`b918bad`): a killed scope terminates the task
            // here; a merely-cancelled one sees `false` and runs its
            // defers by ordinary returns.
            pool::kill_teardown_check(&ctx.scope);
        }
        opened
    }
}

impl parked::Wake for Gate {
    fn wake(&self) {
        let _g = self.state.lock().unwrap();
        self.cv.notify_all();
    }
}

// ---- the C entry surface -------------------------------------------------

use core::ffi::c_void;

pub(crate) fn name_from_raw(ptr: *const u8, len: i64) -> String {
    if ptr.is_null() || len <= 0 {
        return String::new();
    }
    // SAFETY: caller contract — `ptr` addresses `len` readable bytes
    // (codegen passes rodata spawn-site names).
    let bytes = unsafe { core::slice::from_raw_parts(ptr, len as usize) };
    String::from_utf8_lossy(bytes).into_owned()
}

/// Open a scope (`scope { }` entry). `name`/`len` may be null/0 (an
/// unnamed scope). Returns the scope capability handle.
///
/// # Safety
///
/// `name` must address `len` readable bytes when non-null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __wolf_rt_scope_new(name: *const u8, len: i64) -> *mut c_void {
    let name = name_from_raw(name, len);
    let inner = ScopeInner::new(&name, current_scope().as_ref());
    let raw = Arc::into_raw(inner);
    // wolf-lang#896 (#683): a compiled task that leaves inside the block still
    // joins it (the runtime does, `leave.rs`).
    leave::scope_opened(raw);
    raw.cast_mut().cast()
}

/// Spawn `entry(env)` under `scope`. `env` moves: the task owns it
/// from this call on (`move`; the checker proved the transfer).
/// `entry` returns 0 for normal completion or an error tag
/// (`[abi.err]` first-register discipline) to fail the scope.
///
/// # Safety
///
/// `scope` must be a live handle from [`__wolf_rt_scope_new`];
/// `entry` must be callable with `env`; `name` as in scope_new.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __wolf_rt_scope_spawn(
    scope: *mut c_void,
    entry: unsafe extern "C" fn(*mut c_void) -> i64,
    env: *mut c_void,
    name: *const u8,
    name_len: i64,
) {
    // SAFETY: borrow the caller's handle without consuming it.
    let inner = unsafe { std::mem::ManuallyDrop::new(Arc::from_raw(scope.cast::<ScopeInner>())) };
    let name = name_from_raw(name, name_len);
    let name = if name.is_empty() {
        "task".to_string()
    } else {
        name
    };
    pool::spawn_task(
        &inner,
        &name,
        Body::C {
            entry,
            env: SendPtr(env),
            held: leave::in_c(),
        },
    );
}

/// A raw pointer a `par` chunk task carries across the spawn: the
/// source buffer (read-only for the whole `par`), the result buffer
/// (each chunk writes its own disjoint slots), the fn value's record.
struct ParPtr(*mut u8);
// SAFETY: `[conc.task.par]` — the reads share a claim held for the whole
// expression, the writes go to pairwise disjoint slots, and the owner
// joins before either buffer is observed again.
unsafe impl Send for ParPtr {}

/// The compiled per-element shim `par` calls: `(record, &xs[i],
/// &out[i]) -> tag`, 0 on success (lowering builds one per call site).
type ParShim = unsafe extern "C" fn(*mut c_void, *const u8, *mut u8) -> i64;

/// One part's loop. `cancelled` is polled every 64 elements: the
/// poll is unobservable (results are in slot order either way) and
/// a per-element poll would cost more than most `f`.
fn par_chunk(
    shim: ParShim,
    rec: *mut c_void,
    (sdata, selem): (*mut u8, usize),
    (odata, oelem): (*mut u8, usize),
    lo: usize,
    hi: usize,
    cancelled: &dyn Fn() -> bool,
) -> i64 {
    for i in lo..hi {
        if (i - lo) % 64 == 63 && cancelled() {
            return 0;
        }
        // SAFETY: `i < n`; the slots are the element sizes lowering
        // built the shim for.
        let t = unsafe { shim(rec, sdata.add(i * selem), odata.add(i * oelem)) };
        if t != 0 {
            return t;
        }
    }
    0
}

/// `xs.par(f)` — `[conc.task.par]` (wolf-lang#409, wolf-lang#390). Allocates
/// the `n`-slot result in the CALLER's ambient region, splits `0..n`
/// into `k = min(n, W)` contiguous chunks whose lengths differ by at
/// most one (`[conc.task.par.chunk]`), runs each chunk as one task of
/// a fresh scope — or on the calling task when `k == 1` — and joins.
/// A chunk stops at its first failure and fails the scope, which
/// cancels its siblings (`[conc.task.fail]`); a sibling observes the
/// cancellation between elements. Writes the result header to
/// `out_hdr` and returns 0, or the first failure's tag.
///
/// The source's element size is `elem`, the caller's to pass since the
/// list header stopped carrying it (wolf-lang#1177); the entry was
/// `__wolf_rt_par_map` before, without it, and that name is not defined
/// any more, so an object compiled for the old header does not link.
///
/// # Safety
///
/// `hdr` must be a live list header of `elem`-byte elements; `shim` must
/// be callable with `rec` and element/result slots of `elem` and
/// `out_elem` bytes; `out_hdr` must address a writable `i64`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __wolf_rt_par32_map(
    hdr: i64,
    elem: i64,
    shim: ParShim,
    rec: *mut c_void,
    out_elem: i64,
    out_hdr: *mut i64,
) -> i64 {
    let (sdata, n) = crate::list::raw_parts(hdr as *mut crate::list::ListHdr);
    let selem = elem.max(1) as usize;
    let oelem = out_elem.max(1) as usize;
    let (out, odata) = crate::list::new_list_len(oelem, n);
    // SAFETY: the caller's slot.
    unsafe { *out_hdr = out as i64 };
    if n == 0 {
        return 0;
    }
    let k = n.min(pool::worker_target()).max(1);
    if k == 1 {
        return par_chunk(shim, rec, (sdata, selem), (odata, oelem), 0, n, &|| false);
    }
    let inner = ScopeInner::new("par", current_scope().as_ref());
    // In a callback from C a killed proc's `par` still answers, and whole.
    let held = leave::in_c();
    let (base, extra) = (n / k, n % k);
    let mut lo = 0;
    for c in 0..k {
        let hi = lo + base + usize::from(c < extra);
        let (s, o, r) = (ParPtr(sdata), ParPtr(odata), ParPtr(rec.cast()));
        pool::spawn_task(
            &inner,
            "par",
            Body::Rust(Box::new(move |ctx| {
                let (s, o, r) = (s, o, r);
                let mut part = Part {
                    shim,
                    rec: r.0.cast(),
                    src: (s.0, selem),
                    out: (o.0, oelem),
                    lo,
                    hi,
                    ctx,
                    held,
                };
                // Entered as every compiled task is (wolf-lang#1641): a
                // killed element leaves at its park.
                // SAFETY: `part` outlives the call, and nothing lies
                // between this frame and the entry.
                let t = unsafe { leave::run_compiled_held(run_part, (&raw mut part).cast(), held) };
                if t == 0 {
                    scope::ExitReason::Normal
                } else if t == CANCEL_TAG && ctx.scope.is_killed() {
                    scope::ExitReason::Killed
                } else {
                    scope::ExitReason::Error { tag: t }
                }
            })),
        );
        lo = hi;
    }
    let tag = match inner.join() {
        None => 0,
        Some(scope::ExitReason::Error { tag }) => tag,
        Some(_) => -1,
    };
    drop(inner);
    // wolf-lang#1641: the join is a park, as a scope's is: a killed task
    // leaves here, its elements gone, never back into the program.
    // SAFETY: the shim's last step; nothing here is left to drop.
    unsafe { leave::leave_if_killed() };
    tag
}

/// One part of a `par`, as its entry's environment.
struct Part<'a> {
    shim: ParShim,
    rec: *mut c_void,
    src: (*mut u8, usize),
    out: (*mut u8, usize),
    lo: usize,
    hi: usize,
    ctx: &'a TaskCtx,
    held: bool,
}

/// The entry [`leave::run_compiled`] enters for one part. A leave discards
/// this frame, so it holds nothing that is to be dropped.
unsafe extern "C" fn run_part(env: *mut c_void) -> i64 {
    // SAFETY: the spawning closure's own `Part`, alive for the call.
    let p = unsafe { &*env.cast::<Part<'_>>() };
    par_chunk(p.shim, p.rec, p.src, p.out, p.lo, p.hi, &|| {
        // A sibling's failure or a kill, after which nobody reads the
        // result. An enclosing cancellation is not one (`[conc.task.par.fail]`):
        // the `par` still answers, and with every element computed.
        p.ctx.scope.has_failed() || (p.ctx.scope.is_killed() && !p.held)
    })
}

/// Scope exit: join all children (`[conc.task.join]`), free the
/// handle, return 0 on success or the first failure's error tag —
/// the `[conc.task.fail]` re-raise (a Rust-side panic reason reports
/// tag -1; compiled tasks trap the process before reaching here).
///
/// # Safety
///
/// `scope` must be a live handle from [`__wolf_rt_scope_new`]; it is
/// dead after this call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __wolf_rt_scope_join_free(scope: *mut c_void) -> i64 {
    leave::scope_closed(scope.cast::<ScopeInner>().cast_const());
    let tag = {
        // SAFETY: consumes the caller's handle.
        let inner = unsafe { Arc::from_raw(scope.cast::<ScopeInner>()) };
        match inner.join() {
            None => 0,
            Some(ExitReason::Error { tag }) => tag,
            Some(_) => -1,
        }
    };
    // wolf-lang#896 (#683): the join is a park (its killed children leave at
    // theirs); a killed task leaves here, never back into the program.
    // SAFETY: called by compiled code directly; `inner` is dropped.
    unsafe { leave::leave_if_killed() };
    tag
}

/// The explicit `checkpoint()` cancel poll (`[conc.cancel.points]`):
/// 1 when the calling task's scope has been cancelled, else 0.
#[unsafe(no_mangle)]
pub extern "C" fn __wolf_rt_task_checkpoint() -> i8 {
    match current_scope() {
        Some(s) => {
            let c = s.is_cancelled();
            hooks::sched_point(SchedEvent::CancelCheck {
                scope: s.id(),
                cancelled: c,
            });
            i8::from(c)
        }
        None => 0,
    }
}

/// A region value crossing a spawn boundary (move semantics across
/// threads — `sync.transfer`'s runtime half). v0: identity; the
/// happens-before edge is `[conc.mm.hb.move]`, delivered by the
/// scheduler's own synchronization. This is the seam where the
/// checked profile retags the region's granules (quarantine)
/// and `9c337ba` records the ownership transfer.
///
/// # Safety
///
/// `handle` must be a live region handle; the caller may not touch
/// it after the transfer (the checker's move rule).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __wolf_rt_region_transfer(handle: *mut c_void) -> *mut c_void {
    hooks::sched_point(SchedEvent::RegionTransfer);
    // `b918bad` ledger half: ownership leaves the donor proc at the move;
    // the receiver attaches via `__wolf_rt_region_adopt` (in-flight
    // regions belong to the channel — `[conc.chan.move]`).
    proc::region_transferred(handle as usize);
    handle
}

/// Write the structured task dump (Target 8) to stderr: live scopes,
/// their live tasks, names and states, grouped by scope tree. The
/// debugger pretty-printers call this.
#[unsafe(no_mangle)]
pub extern "C" fn __wolf_rt_dump_tasks() {
    use std::io::Write as _;
    let mut err = std::io::stderr().lock();
    let _ = err.write_all(dump().as_bytes());
    let _ = err.flush();
}

// ---- acceptance tests ----------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};

    #[test]
    fn scope_joins_all_children() {
        let hits = Arc::new(AtomicUsize::new(0));
        let r = scope("joins", |s| {
            for i in 0..64 {
                let hits = hits.clone();
                s.spawn(&format!("t{i}"), move |_| {
                    hits.fetch_add(1, SeqCst);
                    ExitReason::Normal
                });
            }
        });
        assert!(r.is_ok());
        // The join happened: every child ran before scope() returned.
        assert_eq!(hits.load(SeqCst), 64);
    }

    #[test]
    fn nested_scopes_join_inside_out() {
        let log = Arc::new(std::sync::Mutex::new(Vec::new()));
        let r = scope("outer", |s| {
            let log2 = log.clone();
            s.spawn("child", move |_| {
                let inner_log = log2.clone();
                let r = scope("inner", |s2| {
                    let l = inner_log.clone();
                    s2.spawn("grandchild", move |_| {
                        l.lock().unwrap().push("grandchild");
                        ExitReason::Normal
                    });
                });
                assert!(r.is_ok());
                log2.lock().unwrap().push("child-after-inner");
                ExitReason::Normal
            });
        });
        assert!(r.is_ok());
        assert_eq!(
            *log.lock().unwrap(),
            vec!["grandchild", "child-after-inner"]
        );
    }

    /// The sibling-cancel acceptance (Target 5 / `[conc.task.fail]` /
    /// `[conc.task.fail.owner]`'s runtime half): one child errors,
    /// the sibling blocked at a runtime-owned point observes
    /// cancellation, the parent join returns the error. The
    /// exit-reason shape is snapshotted below.
    #[test]
    fn sibling_cancel_and_reraise() {
        let sibling_saw_cancel = Arc::new(AtomicUsize::new(0));
        let saw = sibling_saw_cancel.clone();
        let r = scope("race", |s| {
            s.spawn("blocked-sibling", move |ctx| {
                // Blocks "forever" (no channel yet — the v0 blocking
                // point); completes only via cancellation.
                ctx.wait_cancelled();
                saw.fetch_add(1, SeqCst);
                ExitReason::Cancelled
            });
            s.spawn("failer", |_| ExitReason::Error { tag: 7 });
        });
        assert_eq!(r, Err(ExitReason::Error { tag: 7 }));
        assert_eq!(sibling_saw_cancel.load(SeqCst), 1);
    }

    /// The exit-reason shape, pinned (acceptance: "snapshot the
    /// exit-reason shape"). Changing this is a reviewed change —
    /// `Killed` is `b918bad`'s reviewed extension (the kill-teardown
    /// outcome, `[conc.proc.kill]`).
    #[test]
    fn exit_reason_shape_snapshot() {
        let shapes = [
            format!("{:?}", ExitReason::Normal),
            format!("{:?}", ExitReason::Error { tag: 7 }),
            format!("{:?}", ExitReason::Panicked),
            format!("{:?}", ExitReason::Cancelled),
            format!("{:?}", ExitReason::Killed),
        ];
        assert_eq!(
            shapes,
            [
                "Normal",
                "Error { tag: 7 }",
                "Panicked",
                "Cancelled",
                "Killed",
            ]
        );
    }

    /// Failure context: first failure in schedule order wins, the
    /// rest attach as context (`[conc.task.fail]`).
    #[test]
    fn first_failure_wins_rest_attach() {
        let gate = Arc::new(Gate::new());
        let g2 = gate.clone();
        let r = scope("multi-fail", |s| {
            let g = gate.clone();
            s.spawn("second", move |ctx| {
                // Held at the gate until cancellation (wait returns
                // false), THEN fails — strictly after "first".
                if !g.wait(ctx) {
                    return ExitReason::Error { tag: 2 };
                }
                ExitReason::Normal
            });
            s.spawn("first", |_| ExitReason::Error { tag: 1 });
        });
        drop(g2);
        assert_eq!(r, Err(ExitReason::Error { tag: 1 }));
    }

    /// A panicking Rust task becomes an exit REASON — no unwind
    /// escapes the scheduler, the scope fails, siblings cancel.
    #[test]
    fn panic_becomes_exit_reason() {
        let r = scope("panicky", |s| {
            s.spawn("boom", |_| panic!("caught at the task boundary"));
        });
        assert_eq!(r, Err(ExitReason::Panicked));
    }

    /// Blocking compensation (Target 6): block `target` tasks in a
    /// runtime-owned primitive, then require compute throughput —
    /// replacement workers must appear or the compute tasks starve
    /// (the test deadlocks and times out without compensation).
    #[test]
    fn blocking_compensation_recovers_throughput() {
        let (target, ..) = {
            // Force pool init so counters are live.
            let _ = scope("warm", |s| s.spawn("t", |_| ExitReason::Normal));
            counters()
        };
        let gate = Arc::new(Gate::new());
        let done = Arc::new(AtomicUsize::new(0));
        let r = scope("compensate", |s| {
            for i in 0..target {
                let g = gate.clone();
                s.spawn(&format!("blocker{i}"), move |ctx| {
                    g.wait(ctx);
                    ExitReason::Normal
                });
            }
            for i in 0..(target * 2) {
                let done = done.clone();
                s.spawn(&format!("compute{i}"), move |_| {
                    done.fetch_add(1, SeqCst);
                    ExitReason::Normal
                });
            }
            // Wait (bounded) for the compute tasks while all core
            // workers sit blocked at the gate.
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
            while done.load(SeqCst) < target * 2 {
                assert!(
                    std::time::Instant::now() < deadline,
                    "compute tasks starved: compensation failed \
                     (counters: {:?})",
                    counters()
                );
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
            gate.open();
        });
        assert!(r.is_ok());
        assert_eq!(done.load(SeqCst), target * 2);
    }

    /// 10k queued tasks are descriptors, not stacks (Target 3's
    /// laziness, testable half): live worker threads stay within the
    /// pool cap while 10k tasks flow through.
    #[test]
    fn ten_k_tasks_bounded_threads() {
        let n = Arc::new(AtomicUsize::new(0));
        let r = scope("10k", |s| {
            for i in 0..10_000 {
                let n = n.clone();
                s.spawn(&format!("t{i}"), move |_| {
                    n.fetch_add(1, SeqCst);
                    ExitReason::Normal
                });
            }
        });
        assert!(r.is_ok());
        assert_eq!(n.load(SeqCst), 10_000);
        let (target, running, _) = counters();
        assert!(
            running <= (target * 8).max(target + 4),
            "worker threads exceeded the cap: {running}"
        );
    }

    /// The dump exists and groups tasks under their scope
    /// (`[conc.task.name]`: existence is contract).
    #[test]
    fn dump_names_scopes_and_tasks() {
        let gate = Arc::new(Gate::new());
        let seen = Arc::new(std::sync::Mutex::new(String::new()));
        let g2 = gate.clone();
        let seen2 = seen.clone();
        let r = scope("dumped", |s| {
            let g = g2.clone();
            s.spawn("held", move |ctx| {
                g.wait(ctx);
                ExitReason::Normal
            });
            // Give the task a moment to be visible, then dump.
            std::thread::sleep(std::time::Duration::from_millis(20));
            *seen2.lock().unwrap() = dump();
            gate.open();
        });
        assert!(r.is_ok());
        let text = seen.lock().unwrap().clone();
        assert!(text.contains("'dumped'"), "dump: {text}");
        assert!(text.contains("'held'"), "dump: {text}");
    }

    /// The seam sees the decisions (Target 7): spawn, join, and the
    /// steal/park/unpark family flow through sched_point in test
    /// builds.
    #[test]
    fn sched_seam_observes_events() {
        use std::sync::Mutex;
        let _serial = hooks::test_hook::SERIAL
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        static SEEN: Mutex<Vec<&'static str>> = Mutex::new(Vec::new());
        hooks::test_hook::set_test_hook(Some(Box::new(|ev| {
            let tag = match ev {
                SchedEvent::Spawn { .. } => "spawn",
                SchedEvent::Park { .. } => "park",
                SchedEvent::Unpark { .. } => "unpark",
                SchedEvent::Steal { .. } => "steal",
                SchedEvent::Join { .. } => "join",
                SchedEvent::CancelCheck { .. } => "cancel-check",
                SchedEvent::RegionTransfer => "region-transfer",
                SchedEvent::ChanSend { .. } => "chan-send",
                SchedEvent::ChanRecv { .. } => "chan-recv",
                SchedEvent::ChanClose { .. } => "chan-close",
                SchedEvent::SelectArm { .. } => "select-arm",
                SchedEvent::Acquire { .. } => "acquire",
                SchedEvent::TimerFire => "timer",
                SchedEvent::IoArrive { .. } => "io-arrive",
                SchedEvent::ProcSpawn { .. } => "proc-spawn",
                SchedEvent::ProcKill { .. } => "proc-kill",
                SchedEvent::ProcExit { .. } => "proc-exit",
            };
            SEEN.lock().unwrap().push(tag);
        })));
        let r = scope("seamed", |s| {
            for i in 0..8 {
                s.spawn(&format!("t{i}"), |_| ExitReason::Normal);
            }
        });
        hooks::test_hook::set_test_hook(None);
        assert!(r.is_ok());
        let seen = SEEN.lock().unwrap();
        assert!(seen.contains(&"spawn"), "no spawn events");
        assert!(seen.contains(&"join"), "no join events");
    }

    /// The C symbol surface end to end: scope_new → spawn → join_free
    /// carries the error tag; the env moves.
    #[test]
    fn c_surface_round_trip() {
        unsafe extern "C" fn ok_body(env: *mut c_void) -> i64 {
            // SAFETY: env is the Box<AtomicUsize> raw from the test.
            let n = unsafe { Box::from_raw(env.cast::<AtomicUsize>()) };
            n.fetch_add(1, SeqCst);
            Box::leak(n); // observed below via the Arc twin
            0
        }
        unsafe extern "C" fn err_body(_env: *mut c_void) -> i64 {
            9
        }
        // SAFETY: entry points used per their documented contract.
        unsafe {
            let name = b"c-scope";
            let sc = __wolf_rt_scope_new(name.as_ptr(), name.len() as i64);
            let counter = Box::into_raw(Box::new(AtomicUsize::new(0)));
            __wolf_rt_scope_spawn(sc, ok_body, counter.cast(), b"ok".as_ptr(), 2);
            __wolf_rt_scope_spawn(sc, err_body, std::ptr::null_mut(), b"err".as_ptr(), 3);
            let tag = __wolf_rt_scope_join_free(sc);
            assert_eq!(tag, 9);
            let counter = Box::from_raw(counter);
            assert_eq!(counter.load(SeqCst), 1);
        }
    }

    /// Region transfer is identity in v0 and fires the seam event.
    #[test]
    fn region_transfer_identity() {
        let h = crate::native::__wolf_rt_region_new();
        // SAFETY: live handle, transferred then freed once.
        unsafe {
            let h2 = __wolf_rt_region_transfer(h);
            assert_eq!(h, h2);
            crate::native::__wolf_rt_region_free(h2);
        }
    }
}

/// wolf-lang#409 — `__wolf_rt_par32_map` driven through its C surface with a
/// Rust shim standing in for the one lowering builds per call site.
#[cfg(test)]
mod par_tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};

    fn list_of(n: usize) -> i64 {
        let (hdr, data) = crate::list::new_list_len(8, n);
        for i in 0..n {
            // SAFETY: `n` 8-byte slots were just allocated.
            unsafe { data.add(i * 8).cast::<i64>().write_unaligned(i as i64) };
        }
        hdr as i64
    }

    fn read(hdr: i64, i: usize) -> i64 {
        let (data, _) = crate::list::raw_parts(hdr as *mut crate::list::ListHdr);
        // SAFETY: `i` is in range at every call site below; 8-byte slots.
        unsafe { data.add(i * 8).cast::<i64>().read_unaligned() }
    }

    unsafe extern "C" fn double(_rec: *mut c_void, inp: *const u8, out: *mut u8) -> i64 {
        // SAFETY: 8-byte element and result slots.
        unsafe {
            let x = inp.cast::<i64>().read_unaligned();
            out.cast::<i64>().write_unaligned(x * 2);
        }
        0
    }

    /// `[conc.task.par.order]`: every slot is `f(xs[i])`, across every
    /// chunk boundary, and the `k == 1` and empty paths agree.
    #[test]
    fn par_results_are_in_input_order() {
        for n in [0usize, 1, 7, 10_000] {
            let src = list_of(n);
            let mut out = 0i64;
            // SAFETY: a live list, a shim for 8-byte slots, a writable out.
            let tag =
                unsafe { __wolf_rt_par32_map(src, 8, double, std::ptr::null_mut(), 8, &mut out) };
            assert_eq!(tag, 0);
            let (_, len) = crate::list::raw_parts(out as *mut crate::list::ListHdr);
            assert_eq!(len, n);
            for i in 0..n {
                assert_eq!(read(out, i), 2 * i as i64, "slot {i} of {n}");
            }
        }
    }

    static RAN: AtomicUsize = AtomicUsize::new(0);

    unsafe extern "C" fn fail_first(_rec: *mut c_void, inp: *const u8, out: *mut u8) -> i64 {
        // SAFETY: 8-byte element and result slots.
        let x = unsafe { inp.cast::<i64>().read_unaligned() };
        RAN.fetch_add(1, SeqCst);
        if x == 0 {
            return 7;
        }
        std::thread::sleep(std::time::Duration::from_millis(1));
        // SAFETY: as above.
        unsafe { out.cast::<i64>().write_unaligned(x) };
        0
    }

    /// `[conc.task.par.fail]`: element 0 fails at once and every other
    /// element sleeps, so a sibling that ran to its end would take the
    /// whole list's worth of milliseconds. The failure's tag re-raises,
    /// and the siblings stop at their next poll — the count stays far
    /// below the list.
    #[test]
    fn par_failure_cancels_siblings() {
        let n = 4_000usize;
        let src = list_of(n);
        let mut out = 0i64;
        RAN.store(0, SeqCst);
        // SAFETY: as in the order test.
        let tag =
            unsafe { __wolf_rt_par32_map(src, 8, fail_first, std::ptr::null_mut(), 8, &mut out) };
        assert_eq!(tag, 7, "the first failure's tag re-raises");
        let ran = RAN.load(SeqCst);
        assert!(
            ran < n / 2,
            "siblings were not cancelled: {ran} of {n} elements ran"
        );
    }

    /// wolf-lang#1641: a killed proc's `par` ends where its elements wait.
    /// None goes on after its wait, and nothing follows the `par`.
    #[test]
    fn a_killed_par_runs_nothing_on() {
        static RAN_ON: AtomicUsize = AtomicUsize::new(0);
        static WAITING: AtomicUsize = AtomicUsize::new(0);
        unsafe extern "C" fn waits(_: *mut c_void, _: *const u8, _: *mut u8) -> i64 {
            WAITING.fetch_add(1, SeqCst);
            // Longer than a loaded machine keeps the test from its kill.
            crate::time::__wolf_rt_time_sleep_ms(10_000);
            RAN_ON.fetch_add(1, SeqCst);
            0
        }
        unsafe extern "C" fn body(_: *mut c_void) -> i64 {
            let src = list_of(8);
            let mut out = 0i64;
            // SAFETY: as in the order test.
            unsafe { __wolf_rt_par32_map(src, 8, waits, std::ptr::null_mut(), 8, &mut out) };
            RAN_ON.fetch_add(100, SeqCst);
            0
        }
        // SAFETY: an entry that takes no environment.
        let p =
            unsafe { super::__wolf_rt_proc_spawn(body, std::ptr::null_mut(), std::ptr::null(), 0) };
        while WAITING.load(SeqCst) == 0 {
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        assert!(super::kill(p).is_ok());
        assert_eq!(super::join(p), Ok(super::ProcExit::Killed));
        std::thread::sleep(std::time::Duration::from_millis(500));
        assert_eq!(RAN_ON.load(SeqCst), 0, "code of a killed proc ran on");
    }

    /// wolf-lang#1645: a cancel of an enclosing scope is polite, so a `par`
    /// under it computes every element. It used to stop at the 64th of each
    /// part and answer all the same.
    #[test]
    fn a_par_under_a_cancelled_scope_is_whole() {
        let n = 10_000usize;
        let done = super::scope("cancelled", |s| {
            s.inner().cancel();
            let src = list_of(n);
            let mut out = 0i64;
            // SAFETY: as in the order test.
            let tag =
                unsafe { __wolf_rt_par32_map(src, 8, double, std::ptr::null_mut(), 8, &mut out) };
            assert_eq!(tag, 0);
            (0..n).filter(|&i| read(out, i) != 2 * i as i64).count()
        });
        assert_eq!(done, Ok(0), "values that nobody computed");
    }
}

/// A proc whose exit sequence panics, run to its end (`helper_rows.rs`).
#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
pub(crate) fn an_exit_sequence_that_panics() {
    let s = ScopeInner::new_proc("planted");
    s.on_quiescent(Box::new(|_| panic!("in the sequence")));
    pool::spawn_task(&s, "main", Body::Rust(Box::new(|_| ExitReason::Normal)));
}

/// Register the calling thread for guard-fault reporting without starting a pool.
pub(crate) fn enter_runtime_thread() {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    stack::enter_thread();
}

/// wolf-lang#931 (wolf-lang#918): the main thread's guard two ways — the query
/// the entry uses and `pthread_getattr_np(3)`'s — for the equivalence
/// test (`tests/main_stack_bounds.rs`). Linux; call it on the main thread.
#[cfg(target_os = "linux")]
#[doc(hidden)]
pub fn main_guard_both() -> (Option<stack::GuardRange>, Option<stack::GuardRange>) {
    stack::main_guard_both()
}

/// The main thread's registration, before user `main` (wolf-lang#931,
/// wolf-lang#918: the cheaper bounds query and a process-lifetime
/// altstack; the same guard, handler and report).
pub(crate) fn enter_main_thread() {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    stack::enter_main_thread();
}
