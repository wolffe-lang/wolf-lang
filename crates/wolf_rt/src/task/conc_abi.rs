//! The `8f49989` native-lowering ABI shims — the additions compiled wolf
//! code needs beyond the frozen s32–`b918bad` surfaces, in their own module
//! (the sprint's footprint rule: new shims land here, the frozen
//! files stay frozen).
//!
//! # The compiled task-return protocol (the s32 extension, reviewed)
//!
//! s32 froze `entry(env) -> i64` as "0 = normal, nonzero = error tag".
//! Native lowering needs a third outcome: a task that stopped because
//! structured cancellation reached it (`[conc.proc.cancel]` /
//! `[conc.task.fail]`'s sibling-cancel) is `Cancelled`, not `Error` —
//! the two feed different exit reasons (a cancelled proc must report
//! reason `cancelled`, and a cancelled sibling is a consequence, not
//! a failure that would win `first_fail`). [`CANCEL_TAG`] is the
//! reserved return value: task/proc entry shims return it when the
//! body's error is the `cancelled` row tag (or after kill teardown),
//! and `pool::run_task` / [`__wolf_rt_proc_spawn_outcome`] map it to
//! the `Cancelled` reason. Real error tags are WIR module tag ids
//! (≥ 1) — the negative space is the runtime's to reserve
//! (`TRAP_ERROR_TAG` = -1 took it first).
//!
//! # The kill-teardown branch (`[conc.proc.kill]`, the c07 handoff)
//!
//! C ABI frames are never unwound (`[conc.cancel.c]`), so kill
//! teardown for compiled bodies is a LOWERING discipline, not an
//! unwind: at every runtime-owned blocking point that returns the
//! cancelled status, and on every error-propagation edge, compiled
//! code calls [`__wolf_rt_task_killed`] — and when it answers 1,
//! returns straight out of the frame WITHOUT running `defer`s or
//! `else` handlers (the no-defer teardown branch codegen owed `b918bad`).
//! What lands vs. what stays refused is the `8f49989` ledger's:
//! blocking-point and error-edge teardown land; kill delivery to a
//! COMPUTE-BOUND native body still awaits the checkpoint story
//! (`--checked` back-edge polls, c07's recorded refusal).
//!
//! wolf-lang#896 (wolf-lang#683): the branch returned ONE frame, so a killed
//! task parked a frame down resumed its caller, and the parks whose
//! rows have no cancellation (`net_read`'s `io`, a sleep, a join)
//! answered the program instead. A compiled task is now entered through
//! `leave::run_compiled`, and every park ends with `leave_if_killed`: a
//! killed task's frames are discarded and the entry answers
//! [`CANCEL_TAG`] — this poll leaves the same way, so the branch it
//! guards is reached only where no compiled task is entered.

use core::ffi::c_void;

use super::pool;
use super::proc::{ProcOutcome, spawn_proc};

/// The reserved compiled-task return value meaning "structured
/// cancellation stopped this body" (`ExitReason::Cancelled` /
/// `ProcExit::Cancelled`, never an error tag). WIR error tags are
/// ≥ 1; -1 is `TRAP_ERROR_TAG`.
pub const CANCEL_TAG: i64 = -2;

thread_local! {
    /// The value a proc's entry shim hands over just before it returns
    /// its protocol word (wolf-lang#272, wolf-lang#268): `[conc.proc.exit]`'s
    /// `normal(value)` for a compiled body whose result is an `int`.
    /// Thread-local and read by [`__wolf_rt_proc_spawn_outcome`] the
    /// instant `entry` returns, with no blocking point between the
    /// stash and the read — the two run on one OS thread in sequence.
    /// Scope tasks never stash (their value is nobody's to report), so
    /// a task the body ran on this thread cannot leave a stale value.
    static PROC_VALUE: core::cell::Cell<i64> = const { core::cell::Cell::new(0) };
}

/// The proc body's `int` result (wolf-lang#272, `[conc.proc.exit]`): the entry
/// shim of a `spawn proc` body calls this before returning 0, and the
/// monitor's reason carries the value as `normal(value)`. A body whose
/// result is not an `int` — a `str`, unit — reports `normal(0)`, the
/// s32 answer.
#[unsafe(no_mangle)]
pub extern "C" fn __wolf_rt_task_value(value: i64) {
    PROC_VALUE.with(|c| c.set(value));
}

/// The kill-teardown poll for compiled bodies: 1 when the calling
/// task's scope sits in a killed tree (`[conc.proc.kill]` step 1 —
/// the caller must return without running further user code), else 0.
/// The cancel twin is the status value the blocking op already
/// returned; this only separates kill from polite cancel.
///
/// wolf-lang#896 (#683): a killed compiled task does not come back from the poll
/// at all — it leaves here ([`super::leave`]), so not even the frame's
/// caller runs on; the 1 is the answer only where no compiled task is
/// entered on this thread.
#[unsafe(no_mangle)]
pub extern "C" fn __wolf_rt_task_killed() -> i8 {
    if super::leave::in_killed_compiled_task() {
        // SAFETY: called by compiled code directly; this frame holds
        // nothing to drop.
        unsafe { super::leave::leave_if_killed() };
    }
    match pool::current_scope() {
        Some(s) => i8::from(s.is_killed()),
        None => 0,
    }
}

/// Spawn `entry(env)` as a proc under the root supervisor — the
/// compiled twin of `__wolf_rt_proc_spawn` with the three-outcome
/// return protocol: `0` → `normal(0)`, [`CANCEL_TAG`] → `cancelled`,
/// any other value → `error(tag)`. (The frozen `b918bad` entry keeps its
/// two-outcome contract for the surfaces that froze against it.)
///
/// The env is COPIED here and owned by the proc (`626231a`,
/// `[abi.native.procenv]`). A task's capture record is charged to its
/// `scope`, which joins before the record dies; a proc has no such
/// extent — it is a failure domain under the root supervisor and
/// outlives its spawner by design — so nothing at the spawn site is
/// entitled to keep the record alive, and the only frame that can own
/// it is the proc's own. The copy is `env_len` bytes; it lives until
/// the body returns. `env_len == 0` spawns with a null env (a body
/// that takes no arguments).
///
/// # Safety
///
/// `env` must address `env_len` readable bytes when `env_len > 0`;
/// `entry` must be callable with a pointer to a copy of those bytes;
/// `name` must address `name_len` readable bytes when non-null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __wolf_rt_proc_spawn_outcome(
    entry: unsafe extern "C" fn(*mut c_void) -> i64,
    env: *const c_void,
    env_len: i64,
    name: *const u8,
    name_len: i64,
) -> u64 {
    let name = super::name_from_raw(name, name_len);
    let name = if name.is_empty() {
        "proc".to_string()
    } else {
        name
    };
    // The proc's own copy of its environment. Read at the spawn site,
    // before this returns, so the caller's slot may be reused the
    // instant it has the id back — a spawn under a loop is sound.
    let owned: Box<[u8]> = if env_len > 0 && !env.is_null() {
        // SAFETY: caller contract — `env` addresses `env_len` bytes.
        unsafe { std::slice::from_raw_parts(env.cast::<u8>(), env_len as usize) }.into()
    } else {
        Box::new([])
    };
    spawn_proc(&name, move |_| {
        // The copy moves into the proc task with the closure and is
        // dropped when the body returns — no registry, no global
        //; the proc frame is the owner.
        let mut owned = owned;
        let env_ptr: *mut c_void = if owned.is_empty() {
            std::ptr::null_mut()
        } else {
            owned.as_mut_ptr().cast()
        };
        // C ABI frames below: suppress the kill-teardown unwind for
        // their whole extent (`[conc.cancel.c]`); the compiled body
        // carries its own teardown branch.
        PROC_VALUE.with(|c| c.set(0));
        let tag = pool::suppress_kill_unwind(|| {
            // SAFETY: caller contract — lowered proc body + the proc's
            // own copy of its env. Entered so that a kill can leave the
            // body at its park (wolf-lang#896, #683).
            unsafe { super::leave::run_compiled(entry, env_ptr) }
        });
        drop(owned);
        match tag {
            0 => ProcOutcome::Value(PROC_VALUE.with(|c| c.replace(0))),
            CANCEL_TAG => ProcOutcome::Cancelled,
            tag => ProcOutcome::Fail { tag },
        }
    })
}

/// Copy a task's capture record into storage its `scope` owns, and
/// answer the copy (wolf-lang#451, wolf-lang#431, `[conc.task.scope]`).
///
/// A task's record is charged to its scope, and `5cb458c` kept it in the
/// spawning frame on the premise that the scope joins before that
/// frame dies. A handle passed as a PARAMETER breaks the
/// premise: the scope joins in the caller, after the callee's frame is
/// gone, and the task read a dead slot — an address for an `int`, a
/// deadlock for a channel. Lowering calls this for exactly that spawn
/// and hands the answer to the frozen `__wolf_rt_scope_spawn` as its
/// env; the copy is read here, before this returns, so the caller's
/// slot may die the instant it has the pointer back. It lives until
/// the scope's last reference drops — after join, since every child
/// holds one — which is `626231a`'s `[abi.native.procenv]` answer for procs
/// with the scope, not the task, as the owner. `env_len == 0` still
/// answers a live (8-byte) block, so the entry never sees null.
///
/// # Safety
///
/// `scope` must be a live handle from `__wolf_rt_scope_new`; `env`
/// must address `env_len` readable bytes when `env_len > 0`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __wolf_rt_scope_env_copy(
    scope: *mut c_void,
    env: *const c_void,
    env_len: i64,
) -> *mut c_void {
    // SAFETY: borrow the caller's handle without consuming it.
    let inner = unsafe {
        std::mem::ManuallyDrop::new(std::sync::Arc::from_raw(scope.cast::<super::ScopeInner>()))
    };
    let bytes: &[u8] = if env_len > 0 && !env.is_null() {
        // SAFETY: caller contract — `env` addresses `env_len` bytes.
        unsafe { std::slice::from_raw_parts(env.cast::<u8>(), env_len as usize) }
    } else {
        &[]
    };
    inner.keep_env(bytes).cast()
}

/// Read the guarded payload word of a sync cell. Valid only while the
/// calling task holds the cell's set (`[conc.when.body]` — the same
/// contract as `__wolf_rt_sync_payload`, as a call so lowered code
/// needs no foreign-memory tokens).
///
/// # Safety
///
/// `cell` must be a live handle from `__wolf_rt_sync_new`, held by
/// the calling task.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __wolf_rt_sync_get(cell: *mut c_void) -> u64 {
    // SAFETY: caller contract — live handle, held.
    unsafe { *super::__wolf_rt_sync_payload(cell) }
}

/// Write the guarded payload word of a sync cell. Same contract as
/// [`__wolf_rt_sync_get`].
///
/// # Safety
///
/// As [`__wolf_rt_sync_get`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __wolf_rt_sync_set(cell: *mut c_void, val: u64) {
    // SAFETY: caller contract — live handle, held.
    unsafe { *super::__wolf_rt_sync_payload(cell) = val }
}

#[cfg(test)]
mod tests {
    use super::super::proc::{ProcExit, monitor};
    use super::super::{ExitReason, scope};
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};

    /// The three-outcome protocol end to end: 0, error tag, and the
    /// cancel sentinel each produce their reason class.
    #[test]
    fn proc_spawn_outcome_maps_the_protocol() {
        unsafe extern "C" fn ok_body(_env: *mut c_void) -> i64 {
            0
        }
        unsafe extern "C" fn err_body(_env: *mut c_void) -> i64 {
            7
        }
        unsafe extern "C" fn cancelled_body(_env: *mut c_void) -> i64 {
            CANCEL_TAG
        }
        // wolf-lang#272: a body whose `int` result rides the stash reports
        // `normal(value)`; the stash is consumed, so the next plain
        // body on this thread is back to `normal(0)`.
        unsafe extern "C" fn valued_body(_env: *mut c_void) -> i64 {
            __wolf_rt_task_value(1540);
            0
        }
        for (body, want) in [
            (
                ok_body as unsafe extern "C" fn(*mut c_void) -> i64,
                ProcExit::Normal { value: 0 },
            ),
            (err_body, ProcExit::Error { tag: 7 }),
            (cancelled_body, ProcExit::Cancelled),
            (valued_body, ProcExit::Normal { value: 1540 }),
            (ok_body, ProcExit::Normal { value: 0 }),
        ] {
            // SAFETY: entry points used per their documented contract.
            let id = unsafe {
                __wolf_rt_proc_spawn_outcome(body, std::ptr::null(), 0, b"t".as_ptr(), 1)
            };
            let m = monitor(id).expect("fresh proc");
            let got = ProcExit::decode(m.recv().expect("one delivery"));
            assert_eq!(got, want);
        }
    }

    /// The proc owns its env (`626231a`, `[abi.native.procenv]`): the
    /// spawner's bytes may be overwritten the instant the id is back,
    /// and every proc still reads the values it was spawned with.
    ///
    /// Deterministic in both directions, not a race that usually
    /// passes: each body WAITS on a gate before it reads its env, the
    /// test clobbers the slot, then opens the gate. A pass-through
    /// runtime (the pre-s87 shape) reads the clobbered slot every
    /// time; the copying runtime reads its own bytes every time. Three
    /// spawns through ONE slot — the shape of `spawn proc` in a loop.
    #[test]
    fn proc_env_is_copied_at_spawn() {
        static GATE: AtomicUsize = AtomicUsize::new(0);
        unsafe extern "C" fn body(env: *mut c_void) -> i64 {
            while GATE.load(SeqCst) == 0 {
                std::thread::yield_now();
            }
            // The env word comes back as the "error tag" so the
            // monitor can observe it.
            // SAFETY: env addresses one i64 (the proc's copy).
            unsafe { *env.cast::<i64>() }
        }
        // The one slot every proc is spawned from. Written and
        // overwritten through a raw pointer — the reads happen in the
        // proc bodies (or, under a pass-through runtime, would), which
        // the compiler cannot see.
        let mut slot: i64 = 0;
        let slot_p: *mut i64 = &mut slot;
        let mut ids = Vec::new();
        for want in [11i64, 22, 33] {
            // SAFETY: slot_p addresses a live i64 for the whole test.
            unsafe { std::ptr::write_volatile(slot_p, want) };
            // SAFETY: slot is one readable i64.
            let id = unsafe {
                __wolf_rt_proc_spawn_outcome(
                    body,
                    slot_p.cast_const().cast(),
                    8,
                    b"env".as_ptr(),
                    3,
                )
            };
            ids.push((id, want));
        }
        // Every proc is spawned and parked at the gate; clobber the
        // one slot they were all spawned from, THEN let them read.
        // SAFETY: as above.
        unsafe { std::ptr::write_volatile(slot_p, -1) };
        GATE.store(1, SeqCst);
        for (id, want) in ids {
            let m = monitor(id).expect("fresh proc");
            let got = ProcExit::decode(m.recv().expect("one delivery"));
            assert_eq!(
                got,
                ProcExit::Error { tag: want },
                "the proc read the slot's LATER value — the env was not copied"
            );
        }
    }

    /// wolf-lang#451 (wolf-lang#431): a task env copied at the seam is read
    /// from the scope's copy, not from the slot it was packed in. The
    /// shape of a handle passed as a parameter: three spawns through
    /// ONE slot, the slot clobbered before any task reads, as a callee
    /// frame is dead before the caller's scope joins. A pass-through
    /// (the pre-s179 frame slot) sums -3; the copy sums 66.
    #[test]
    fn task_env_is_copied_into_the_scope() {
        static GATE: AtomicUsize = AtomicUsize::new(0);
        static SUM: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(0);
        unsafe extern "C" fn body(env: *mut c_void) -> i64 {
            while GATE.load(SeqCst) == 0 {
                std::thread::yield_now();
            }
            // SAFETY: env addresses one i64 (the scope's copy).
            SUM.fetch_add(unsafe { *env.cast::<i64>() }, SeqCst);
            0
        }
        let mut slot: i64 = 0;
        let slot_p: *mut i64 = &mut slot;
        let mut kept = 0;
        let r = scope("env-copy", |s| {
            let inner = s.inner().clone();
            let raw = std::sync::Arc::into_raw(inner.clone());
            for want in [11i64, 22, 33] {
                // SAFETY: slot_p addresses a live i64 for the whole test;
                // raw is a live handle; the env is one readable i64.
                unsafe {
                    std::ptr::write_volatile(slot_p, want);
                    let env = __wolf_rt_scope_env_copy(raw.cast_mut().cast(), slot_p.cast(), 8);
                    assert_ne!(env.cast::<i64>(), slot_p, "the env was not copied");
                    super::super::__wolf_rt_scope_spawn(
                        raw.cast_mut().cast(),
                        body,
                        env,
                        b"e".as_ptr(),
                        1,
                    );
                }
            }
            // SAFETY: as above.
            unsafe { std::ptr::write_volatile(slot_p, -1) };
            kept = inner.kept_envs();
            // An argument-less body still gets a live block.
            // SAFETY: raw is live; a zero length reads nothing.
            let empty =
                unsafe { __wolf_rt_scope_env_copy(raw.cast_mut().cast(), std::ptr::null(), 0) };
            assert!(!empty.is_null());
            // SAFETY: rebalance the clone above; scope_env_copy borrows.
            drop(unsafe { std::sync::Arc::from_raw(raw) });
            GATE.store(1, SeqCst);
        });
        assert_eq!(r, Ok(()));
        assert_eq!(kept, 3, "one kept record per spawn");
        assert_eq!(
            SUM.load(SeqCst),
            66,
            "a task read the slot's LATER value — the env was not copied"
        );
    }

    /// A compiled task returning [`CANCEL_TAG`] records `Cancelled`,
    /// never a scope failure (the pool-mapping half of the protocol).
    #[test]
    fn cancel_tag_is_not_a_scope_failure() {
        unsafe extern "C" fn cancelled_body(env: *mut c_void) -> i64 {
            // SAFETY: env is the AtomicUsize raw from the test.
            unsafe { &*env.cast::<AtomicUsize>() }.fetch_add(1, SeqCst);
            CANCEL_TAG
        }
        let ran = AtomicUsize::new(0);
        let r = scope("cancel-tag", |s| {
            let raw = std::sync::Arc::into_raw(s.inner().clone());
            let env = std::ptr::from_ref(&ran).cast_mut().cast();
            // Drive through the C spawn surface so run_task's mapping
            // is the thing under test.
            unsafe {
                super::super::__wolf_rt_scope_spawn(
                    raw.cast_mut().cast(),
                    cancelled_body,
                    env,
                    b"c".as_ptr(),
                    1,
                );
                // scope_spawn borrows; rebalance the clone above.
                drop(std::sync::Arc::from_raw(raw));
            }
        });
        // Not an error: the scope joins clean.
        assert_eq!(r, Ok(()));
        assert_eq!(ran.load(SeqCst), 1);
    }

    /// The killed poll answers from the calling task's scope chain.
    #[test]
    fn task_killed_polls_the_scope_chain() {
        assert_eq!(__wolf_rt_task_killed(), 0, "root context is never killed");
        let saw = std::sync::Arc::new(AtomicUsize::new(0));
        let saw2 = saw.clone();
        let r = scope("killed-poll", |s| {
            let inner = s.inner().clone();
            s.spawn("probe", move |_| {
                let before = __wolf_rt_task_killed();
                inner.kill();
                let after = __wolf_rt_task_killed();
                saw2.store((before as usize) << 1 | after as usize, SeqCst);
                ExitReason::Cancelled
            });
        });
        // The scope was killed from inside; join sees no failure.
        assert!(r.is_ok() || matches!(r, Err(ExitReason::Cancelled)));
        assert_eq!(saw.load(SeqCst), 0b01, "0 before kill, 1 after");
    }
}
