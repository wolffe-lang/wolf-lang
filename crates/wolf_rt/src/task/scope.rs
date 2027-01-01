//! Scopes (s32 Targets 4/5/8) — the structured-concurrency unit.
//!
//! `scope { spawn f() }`: scope exit joins all children; a scope
//! cannot be exited while a child runs (`[conc.task.join]`). There is
//! **no detached spawn anywhere in this crate** — not private, not
//! "for the stdlib" (the Go/Kotlin leak class is structurally
//! impossible). Scope handles are values: the runtime object here is
//! the capability the checker (c04) keeps inside its region.
//!
//! Failure semantics (`[conc.task.fail]`, `[conc.task.fail.owner]`):
//! a child completing with an error value — or, in the Rust test
//! surface, a panic, which becomes an exit *reason*, never an unwind
//! across the scheduler — cancels its siblings and the blocked
//! owner, and re-raises at the scope exit after the join. Multiple
//! failures surface the first in schedule order; the rest attach as
//! context. Cancellation is cooperative: observed only at
//! runtime-owned blocking points (`[conc.cancel.points]` — here:
//! join and [`ScopeInner::wait_cancelled`]; `f0da6e6` adds channel ops),
//! and a cancelled task's own defers run (`[conc.cancel.defer]` —
//! compiled code's lowering does that by ordinary returns; the
//! cancelled-task-defers-run rule is why cancellation surfaces as a
//! *value* from blocking points, never as a teardown).
//!
//! Observability floor (Target 8): every task carries a name
//! (spawn-site default) and its scope id; scopes register in a global
//! (lazily created) registry so [`dump`] can emit the structured
//! scope-tree dump the debugger's pretty-printers consume.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::SeqCst};
use std::sync::{Arc, Condvar, Mutex, OnceLock, Weak};

use super::hooks::{SchedEvent, sched_point};
use super::pool;

/// How a task or scope run ended. This shape is pinned by snapshot
/// (the sibling-cancel acceptance test); extending it is a reviewed
/// change — `b918bad`'s proc exit reasons (`[conc.proc.exit]`) build on it
/// (`Killed` is that reviewed extension: the kill-teardown outcome of
/// `[conc.proc.kill]`, distinct from `Cancelled` because the two run
/// different defer laws — the signature distinction).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExitReason {
    /// Completed with its value.
    Normal,
    /// Completed with an error value; the tag travels.
    Error {
        /// The error row tag, as codegen passes it (i64 register).
        tag: i64,
    },
    /// A Rust-side task panicked: caught at the task boundary and
    /// carried as a reason — panics never unwind across the scheduler.
    Panicked,
    /// Structured cancellation reached the task at a blocking point.
    Cancelled,
    /// Kill teardown reached the task at a blocking point: the task
    /// terminated WITHOUT running further user code
    /// (`[conc.proc.kill]` step 1 — contrast `Cancelled`, whose
    /// blocking point returns a value and lets defers run).
    Killed,
}

impl ExitReason {
    /// Failures fail the scope; `Cancelled` and `Killed` are
    /// consequences, not causes, and `Normal` is success.
    fn is_failure(&self) -> bool {
        matches!(self, ExitReason::Error { .. } | ExitReason::Panicked)
    }
}

/// Dump-visible task state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskState {
    /// Spawned, not yet picked up by a worker.
    Queued,
    /// Running on a worker.
    Running,
    /// Blocked at a runtime-owned blocking point.
    Blocked,
}

/// Task-id hasher: ids are sequential u64s, SipHash buys nothing and
/// sits on the sub-microsecond spawn path — a Fibonacci multiply
/// spreads them fine.
#[derive(Default)]
struct IdHasher(u64);

impl std::hash::Hasher for IdHasher {
    fn finish(&self) -> u64 {
        self.0
    }
    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 = (self.0 ^ u64::from(b)).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        }
    }
    fn write_u64(&mut self, n: u64) {
        self.0 = n.wrapping_mul(0x9E37_79B9_7F4A_7C15);
    }
}

type IdMap<V> = HashMap<u64, V, std::hash::BuildHasherDefault<IdHasher>>;

struct ScopeState {
    /// Children spawned and not yet finished (run + cancellation
    /// drain included) — join waits for zero.
    live: usize,
    /// First failure in schedule order (first recorded here wins).
    first_fail: Option<ExitReason>,
    /// The rest, attached as context (`[conc.task.fail]`).
    context: Vec<ExitReason>,
    /// Live children for the dump: id → (name, state).
    tasks: IdMap<(std::sync::Arc<str>, TaskState)>,
    /// A proc scope's exit sequence (wolf-lang#1249): taken by the
    /// [`ScopeInner::child_done`] that brings `live` to 0, and run once
    /// the lock is released.
    on_quiescent: Option<ExitHook>,
    /// Whether an exit hook was installed (the debug check's witness).
    hooked: bool,
    /// Threads asleep on this scope's condvar (wolf-lang#1249): counted
    /// under the lock before each wait and uncounted after it, so a wake
    /// decided under the same lock knows whether anyone can hear it.
    sleepers: u32,
}

/// What a proc scope runs when its last task is done: the proc's exit
/// sequence, given the scope's first failure.
pub(crate) type ExitHook = Box<dyn FnOnce(Option<ExitReason>) + Send>;

/// The runtime scope object — the capability behind a `scope` block's
/// handle value.
pub struct ScopeInner {
    id: u64,
    name: Box<str>,
    parent: Option<Weak<ScopeInner>>,
    /// A proc's own scope ([`ScopeInner::new_proc`]): parentless, and
    /// quiescent once, when its exit hook runs.
    proc_scope: bool,
    cancelled: AtomicBool,
    /// Kill teardown (`b918bad`, `[conc.proc.kill]`): a killed scope is also
    /// cancelled, but blocking points additionally refuse to return to
    /// user code (proc.rs's `kill_teardown_check`). The flag lives on
    /// the scope — not the proc — so the channel/when blocking paths
    /// need no proc-layer linkage.
    killed: AtomicBool,
    /// Counted in [`__wolf_rt_kills_open`].
    pub(super) kill_open: AtomicBool,
    state: Mutex<ScopeState>,
    cv: Condvar,
    /// Task capture records the runtime copied at the spawn seam
    /// (wolf-lang#451, wolf-lang#431): a spawn through a handle the spawning
    /// frame did not open cannot keep its record in that frame, so
    /// [`super::conc_abi::__wolf_rt_scope_env_copy`] parks a copy here.
    /// Freed when the last `Arc` drops — every child holds one until
    /// it finishes, so no task outlives the record it reads.
    envs: Mutex<Vec<Box<[u64]>>>,
}

static NEXT_SCOPE: AtomicU64 = AtomicU64::new(1);
static NEXT_TASK: AtomicU64 = AtomicU64::new(1);

/// wolf-lang#803 (`[os.proc.fork]`): the tasks live in the whole
/// process — spawned and not yet done, queued, running or parked — the
/// count the fork's `busy` rule reads. Every task is a child of a scope
/// (the only spawn is scoped), so the scope's own bookkeeping keeps
/// it: up at [`ScopeInner::add_child`], down at [`ScopeInner::child_done`].
static LIVE_TASKS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// wolf-lang#803: tasks live anywhere in the process now.
#[cfg(unix)]
pub(crate) fn live_tasks() -> usize {
    LIVE_TASKS.load(SeqCst)
}

/// wolf-lang#1249 (`[os.proc.fork]`): a proc counts as one live task of
/// its own, from its spawn to its exit sequence's last act — the span a
/// second task's count covered while a reaper task ran the sequence.
pub(crate) fn hold_live() {
    LIVE_TASKS.fetch_add(1, SeqCst);
}

/// The proc's count, released as its exit sequence's last act.
pub(crate) fn release_live() {
    LIVE_TASKS.fetch_sub(1, SeqCst);
}

/// Global scope registry for the dump. Lazily created on first scope
/// (a binary that never opens a scope never touches it).
static REGISTRY: OnceLock<Mutex<Vec<Weak<ScopeInner>>>> = OnceLock::new();

/// The kills in progress: up at a scope's kill, down when nothing can ask
/// that scope any more, at the end of its proc's exit sequence. Every call
/// that lets a killed task leave asks this first, so a program pays one load
/// and a branch there while nobody is being killed, and never walks a scope
/// chain (wolf-lang#1641). Compiled code reads the word by its name after a
/// call into C, as a plain load.
///
/// **A look that comes too early loses nothing.** The count goes up before
/// either of the scope's own flags, so a task that has learned of its kill by waiting
/// sees the count too. One that has not may read an old 0 and go on: the
/// count stays up until that very task has ended, and its next look, at the
/// next wait, print, file call or return from C, finds it.
#[unsafe(no_mangle)]
#[allow(non_upper_case_globals)] // a linker symbol
pub static __wolf_rt_kills_open: std::sync::atomic::AtomicU32 =
    std::sync::atomic::AtomicU32::new(0);

#[inline]
pub(crate) fn any_kill() -> bool {
    __wolf_rt_kills_open.load(SeqCst) != 0
}

impl Drop for ScopeInner {
    fn drop(&mut self) {
        self.kill_over();
    }
}

impl ScopeInner {
    /// Open a scope. `parent` is the creating task's scope, if any.
    pub fn new(name: &str, parent: Option<&Arc<ScopeInner>>) -> Arc<ScopeInner> {
        Self::open(name, parent, false)
    }

    /// Open a proc's own scope (wolf-lang#1249): parentless, the failure
    /// domain's boundary, so enclosing cancellation never reaches into
    /// it. Its exit hook ([`Self::on_quiescent`]) must be installed
    /// before its first child.
    pub(crate) fn new_proc(name: &str) -> Arc<ScopeInner> {
        Self::open(name, None, true)
    }

    fn open(name: &str, parent: Option<&Arc<ScopeInner>>, proc_scope: bool) -> Arc<ScopeInner> {
        let scope = Arc::new(ScopeInner {
            id: NEXT_SCOPE.fetch_add(1, SeqCst),
            name: name.into(),
            parent: parent.map(Arc::downgrade),
            proc_scope,
            cancelled: AtomicBool::new(false),
            killed: AtomicBool::new(false),
            kill_open: AtomicBool::new(false),
            state: Mutex::new(ScopeState {
                live: 0,
                first_fail: None,
                context: Vec::new(),
                tasks: IdMap::default(),
                on_quiescent: None,
                hooked: false,
                sleepers: 0,
            }),
            cv: Condvar::new(),
            envs: Mutex::new(Vec::new()),
        });
        let reg = REGISTRY.get_or_init(|| Mutex::new(Vec::new()));
        let mut reg = reg.lock().unwrap();
        reg.retain(|w| w.strong_count() > 0);
        reg.push(Arc::downgrade(&scope));
        scope
    }

    /// Keep `bytes` alive as long as this scope, and answer where they
    /// live (wolf-lang#451). The words are 8-aligned, which every flat capture
    /// layout is (`pack_task_env` rounds each field to 8).
    pub(crate) fn keep_env(&self, bytes: &[u8]) -> *mut u8 {
        let mut words = vec![0u64; bytes.len().div_ceil(8).max(1)].into_boxed_slice();
        // SAFETY: `words` holds at least `bytes.len()` bytes and the
        // two buffers are distinct allocations.
        unsafe {
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), words.as_mut_ptr().cast(), bytes.len());
        }
        let p = words.as_mut_ptr().cast::<u8>();
        // Moving the Box into the Vec moves the pointer, not the heap
        // block it names, so `p` stays valid until the scope drops.
        self.envs.lock().unwrap().push(words);
        p
    }

    /// How many copied records this scope holds (tests).
    #[cfg(test)]
    pub(crate) fn kept_envs(&self) -> usize {
        self.envs.lock().unwrap().len()
    }

    /// Stable scope id (dump + hook payloads).
    pub fn id(&self) -> u64 {
        self.id
    }

    /// Cancelled, directly or through an enclosing scope (the scope
    /// is the cancellation unit, owner included — Trio posture).
    pub fn is_cancelled(&self) -> bool {
        if self.cancelled.load(SeqCst) {
            return true;
        }
        match &self.parent {
            Some(p) => p.upgrade().is_some_and(|p| p.is_cancelled()),
            None => false,
        }
    }

    /// Cancelled itself, by the failure of a child of its own, and not
    /// merely through an enclosing scope. For a scope nobody else can name.
    pub(crate) fn has_failed(&self) -> bool {
        self.cancelled.load(SeqCst)
    }

    /// Deliver structured cancellation: siblings and the blocked
    /// owner observe it at their next blocking point.
    pub fn cancel(&self) {
        self.cancelled.store(true, SeqCst);
        // Wake everything blocked on this scope (join, wait points).
        {
            let _g = self.state.lock().unwrap();
            self.cv.notify_all();
        }
        // And every parked wait in the process, which re-checks its own
        // scope chain (wolf-lang#716: parked waits no longer poll on a timer).
        super::parked::wake_all();
    }

    /// Deliver kill teardown (`[conc.proc.kill]` step 1): the scope is
    /// cancelled AND marked killed, so blocking points terminate their
    /// task without returning to user code (defers do not run). Only
    /// the proc layer calls this — there is no task-level kill in the
    /// language.
    pub fn kill(&self) {
        // Counted before the flag, and taken back when the flag was up
        // already (wolf-lang#1689): `kill_over` may run at any moment, and it
        // takes one off only for a flag it finds, so the count is never
        // below the kills in progress.
        __wolf_rt_kills_open.fetch_add(1, SeqCst);
        #[cfg(test)]
        wake_seam::pause(wake_seam::At::KillCount, self.id);
        if self.kill_open.swap(true, SeqCst) {
            __wolf_rt_kills_open.fetch_sub(1, SeqCst);
        }
        self.killed.store(true, SeqCst);
        self.cancel();
    }

    /// The scope's tasks have all ended: its kill, if there was one, is no
    /// longer in progress.
    pub(crate) fn kill_over(&self) {
        if self.kill_open.swap(false, SeqCst) {
            __wolf_rt_kills_open.fetch_sub(1, SeqCst);
        }
    }

    /// Killed, directly or through an enclosing scope (kill reaches
    /// the whole proc task tree, same chain walk as [`Self::is_cancelled`]).
    pub fn is_killed(&self) -> bool {
        if self.killed.load(SeqCst) {
            return true;
        }
        match &self.parent {
            Some(p) => p.upgrade().is_some_and(|p| p.is_killed()),
            None => false,
        }
    }

    /// The root of this scope's parent chain — the proc-root scope for
    /// scopes inside a proc (proc.rs's scope→proc attribution). A
    /// dropped mid-chain parent terminates the walk (v0: scopes
    /// outlive their tasks in every supported shape).
    pub fn root(self: &Arc<ScopeInner>) -> Arc<ScopeInner> {
        let mut cur = self.clone();
        while let Some(p) = cur.parent.as_ref().and_then(Weak::upgrade) {
            cur = p;
        }
        cur
    }

    /// Register a child about to be spawned; returns its task id.
    /// The name is shared with the task object (one allocation on the
    /// spawn path — it is on the sub-microsecond budget).
    pub fn add_child(&self, name: &std::sync::Arc<str>) -> u64 {
        let id = NEXT_TASK.fetch_add(1, SeqCst);
        LIVE_TASKS.fetch_add(1, SeqCst);
        let mut st = self.state.lock().unwrap();
        st.live += 1;
        st.tasks.insert(id, (name.clone(), TaskState::Queued));
        id
    }

    /// Install a proc scope's exit hook. It must come before the scope's
    /// first child: `live` can reach 0 only after a child has counted in
    /// ([`Self::add_child`], under this lock) and finished, so a hook
    /// installed first is always there when the last child is done.
    pub(crate) fn on_quiescent(&self, hook: ExitHook) {
        let mut st = self.state.lock().unwrap();
        debug_assert!(
            self.proc_scope && st.live == 0 && !st.hooked,
            "an exit hook goes on a proc scope once, before its first child"
        );
        st.on_quiescent = Some(hook);
        st.hooked = true;
    }

    /// Dump-state transition for a live child.
    pub fn child_state(&self, id: u64, state: TaskState) {
        let mut st = self.state.lock().unwrap();
        if let Some(t) = st.tasks.get_mut(&id) {
            t.1 = state;
        }
    }

    /// A child finished with `reason`. Failures cancel the scope
    /// (`[conc.task.fail]`); the last child out wakes the join.
    pub fn child_done(&self, id: u64, reason: ExitReason) {
        // wolf-lang#803 (`[os.proc.fork]`): the process-wide count drops FIRST, so a
        // join that sees this scope's last child done also sees no task
        // live — a fork right after the join is never `busy` for a task that
        // has ended. (Dropping it after the lock let `main` leave the join
        // and fork before the worker got there: 1 to 24 forks of 300 were
        // `busy` on a development host, and CI's 4-vcpu runner met it in
        // `the_busy_rule_and_the_pool`.) The worker still runs the rest of
        // its task's epilogue; the fork's hold waits for it to come to rest.
        LIVE_TASKS.fetch_sub(1, SeqCst);
        let mut st = self.state.lock().unwrap();
        st.tasks.remove(&id);
        if reason.is_failure() {
            if st.first_fail.is_none() {
                st.first_fail = Some(reason);
                drop(st);
                self.cancel();
                st = self.state.lock().unwrap();
            } else {
                st.context.push(reason);
            }
        } else if matches!(reason, ExitReason::Cancelled | ExitReason::Killed) {
            st.context.push(reason);
        }
        st.live -= 1;
        // wolf-lang#1249 step 4: wake only when someone sleeps here. On Linux
        // `notify_all` is a futex syscall whether or not anyone waits, and a
        // proc scope's last child never has anyone to wake. Every sleeper
        // counts itself under this lock before it waits, so a count of 0
        // read under it cannot miss one.
        if st.live == 0 && st.sleepers > 0 {
            #[cfg(test)]
            wake_seam::SCOPE_WAKES.fetch_add(1, SeqCst);
            self.cv.notify_all();
        }
        // wolf-lang#1249: the last child out of a proc scope runs the
        // proc's exit sequence. It is decided and taken under the lock,
        // and run only after the lock is released: the sequence takes the
        // registry's lock and the proc's, and a kill takes the registry's
        // and then a scope's.
        let exit = if st.live == 0 {
            debug_assert!(
                !self.proc_scope || st.hooked,
                "a proc scope's last child finished with no exit hook installed"
            );
            st.on_quiescent
                .take()
                .map(|hook| (hook, st.first_fail.take()))
        } else {
            None
        };
        drop(st);
        if let Some((hook, first_fail)) = exit {
            run_exit_hook(hook, first_fail);
        }
    }

    /// Scope-exit join (`[conc.task.join]`): block until every child
    /// has completed or finished its cancellation, then re-raise the
    /// first failure. The wait is a runtime-owned blocking point with
    /// blocking compensation (Target 6).
    pub fn join(&self) -> Option<ExitReason> {
        sched_point(SchedEvent::Join { scope: self.id });
        pool::blocking(|| {
            #[cfg(test)]
            wake_seam::pause(wake_seam::At::Join, self.id);
            let mut st = self.state.lock().unwrap();
            while st.live > 0 {
                st.sleepers += 1;
                st = self.cv.wait(st).unwrap();
                st.sleepers -= 1;
            }
        });
        self.state.lock().unwrap().first_fail.take()
    }

    /// A runtime-owned blocking point that completes only when the
    /// scope is cancelled — predates `f0da6e6`'s channels as the "blocked
    /// forever" stand-in (the sibling-cancel acceptance still uses
    /// it). Fires a cancel-check event on every wakeup.
    pub fn wait_cancelled(&self) {
        pool::blocking(|| {
            // Enclosing-scope cancellation notifies a *parent's* cv, not
            // ours: the parked registry nudges us instead (wolf-lang#716); the
            // det domain keeps its poll.
            let poll = super::hooks::det_in_domain();
            let _parked = (!poll).then(|| super::parked::park_on(self));
            let mut st = self.state.lock().unwrap();
            loop {
                let cancelled = self.is_cancelled();
                sched_point(SchedEvent::CancelCheck {
                    scope: self.id,
                    cancelled,
                });
                if cancelled {
                    return;
                }
                st.sleepers += 1;
                st = if poll {
                    self.cv
                        .wait_timeout(st, std::time::Duration::from_millis(5))
                        .unwrap()
                        .0
                } else {
                    self.cv.wait(st).unwrap()
                };
                st.sleepers -= 1;
            }
        });
        // Kill teardown (`b918bad`): a killed scope's task terminates here
        // rather than resuming user code (`[conc.proc.kill]` step 1).
        pool::kill_teardown_check(self);
    }

    /// Threads asleep on this scope's condvar now (tests).
    #[cfg(test)]
    pub(crate) fn sleepers(&self) -> u32 {
        self.state.lock().unwrap().sleepers
    }

    /// Children not yet finished (tests).
    #[cfg(test)]
    pub(crate) fn live(&self) -> usize {
        self.state.lock().unwrap().live
    }

    /// Failure context attached after the first (`[conc.task.fail]`).
    pub fn context(&self) -> Vec<ExitReason> {
        self.state.lock().unwrap().context.clone()
    }

    fn dump_into(&self, out: &mut String) {
        use std::fmt::Write as _;
        let st = self.state.lock().unwrap();
        let parent = self.parent.as_ref().and_then(|w| w.upgrade()).map(|p| p.id);
        let _ = write!(out, "scope #{} '{}'", self.id, self.name);
        if let Some(p) = parent {
            let _ = write!(out, " parent=#{p}");
        }
        let _ = writeln!(
            out,
            " live={} cancelled={}",
            st.live,
            self.cancelled.load(SeqCst)
        );
        let mut tasks: Vec<_> = st.tasks.iter().collect();
        tasks.sort_by_key(|(id, _)| **id);
        for (id, (name, state)) in tasks {
            let _ = writeln!(out, "  task #{id} '{name}' {state:?}");
        }
    }
}

/// Run a proc's exit sequence on the thread whose child ended the proc:
/// a worker after its task's body, or a contained trap's thread before it
/// parks for good. Neither may unwind (a worker into its scheduler loop,
/// or a trap's thread into compiled frames with no unwind tables), so a
/// panic in the sequence, which only a runtime bug can raise, ends the
/// process with one line on standard error, before anything unwinds
/// (`[conc.task.helper]`).
fn run_exit_hook(hook: ExitHook, first_fail: Option<ExitReason>) {
    crate::helper::exit_sequence(|| hook(first_fail));
}

/// Render the structured task dump (Target 8): every live scope with
/// its live tasks, grouped by scope, parents named. Contents are
/// implementation-specified; existence is contract
/// (`[conc.task.name]`).
pub fn dump() -> String {
    let mut out = String::from("wolf-rt tasks:\n");
    if let Some(reg) = REGISTRY.get() {
        let scopes: Vec<Arc<ScopeInner>> = {
            let reg = reg.lock().unwrap();
            reg.iter().filter_map(Weak::upgrade).collect()
        };
        for s in scopes {
            s.dump_into(&mut out);
        }
    }
    out
}

impl super::parked::Wake for ScopeInner {
    fn wake(&self) {
        let _g = self.state.lock().unwrap();
        self.cv.notify_all();
    }
}

/// Test-only seams for wolf-lang#1249 step 4's rows: the two wakes the
/// exit path makes, counted where `notify_all` is called, and a hold that
/// stops a waiter just before it takes its lock. A hold is armed for one
/// scope or proc id, so every other test's scopes and procs pass through.
#[cfg(test)]
pub(crate) mod wake_seam {
    use std::sync::atomic::AtomicUsize;
    use std::sync::{Condvar, Mutex};
    use std::time::{Duration, Instant};

    /// `child_done`'s wake when a scope's `live` reaches 0.
    pub(crate) static SCOPE_WAKES: AtomicUsize = AtomicUsize::new(0);
    /// The exit sequence's wake when it publishes a proc's reason.
    pub(crate) static PUBLISH_WAKES: AtomicUsize = AtomicUsize::new(0);

    #[derive(Clone, Copy, PartialEq, Eq, Debug)]
    pub(crate) enum At {
        /// A scope's `join`, before it takes the scope's lock.
        Join,
        /// `kill`'s wait for a proc's exit, before it takes the proc's lock.
        KillWait,
        /// A scope's `kill`, between the count of kills and its flag.
        KillCount,
    }

    struct Hold {
        at: At,
        id: u64,
        held: bool,
        released: bool,
    }

    static HOLDS: Mutex<Vec<Hold>> = Mutex::new(Vec::new());
    static CV: Condvar = Condvar::new();

    /// The next thread to reach `at` for `id` holds there until [`release`].
    pub(crate) fn arm(at: At, id: u64) {
        HOLDS.lock().unwrap().push(Hold {
            at,
            id,
            held: false,
            released: false,
        });
    }

    pub(crate) fn pause(at: At, id: u64) {
        let mut holds = HOLDS.lock().unwrap();
        let Some(i) = holds
            .iter()
            .position(|h| h.at == at && h.id == id && !h.held)
        else {
            return;
        };
        holds[i].held = true;
        CV.notify_all();
        while !holds.iter().any(|h| h.at == at && h.id == id && h.released) {
            holds = CV.wait(holds).unwrap();
        }
        holds.retain(|h| !(h.at == at && h.id == id));
    }

    /// Whether a thread came to the hold for `at` and `id` within `limit`.
    pub(crate) fn wait_held(at: At, id: u64, limit: Duration) -> bool {
        let deadline = Instant::now() + limit;
        let mut holds = HOLDS.lock().unwrap();
        while !holds.iter().any(|h| h.at == at && h.id == id && h.held) {
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            holds = CV.wait_timeout(holds, deadline - now).unwrap().0;
        }
        true
    }

    pub(crate) fn release(at: At, id: u64) {
        for h in HOLDS.lock().unwrap().iter_mut() {
            if h.at == at && h.id == id {
                h.released = true;
            }
        }
        CV.notify_all();
    }
}
