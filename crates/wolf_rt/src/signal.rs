//! Signal RECEPTION (`d99d81a`, wolf-lang#126) — the program hears the
//! signal, as an EVENT in normal task control flow, never as a callback
//! running in async-signal-handler context.
//!
//! # The safe design (not negotiable)
//!
//! Async-signal-safety makes real handlers a minefield: a handler may
//! call almost nothing (no allocation, no mutex, no wolf code). Every
//! serious runtime converts a signal into a pollable event and handles
//! it in ordinary code — the self-pipe / signalfd pattern. Wolf does
//! the same: [`trampoline`] is the minimal async-signal-safe C-shaped
//! handler (it maps the signal number to a MEANING byte and `write`s
//! ONE byte to a self-pipe — the only steps a handler is allowed), and
//! a dedicated drain thread ([`reader_main`]) reads those bytes in
//! normal thread context and delivers meanings to parked waiters. No
//! wolf code EVER runs in the handler.
//!
//! # The abstraction is by MEANING
//!
//! `os_kill` (the SEND side, `os.rs`) and this RECEIVE side agree on
//! meanings, not raw signal numbers: RELOAD / TERMINATE / QUIT /
//! UPGRADE (the four wws needs), mapped to platform signals at the
//! boundary ([`to_signal`] / [`from_signal`]) — never raw ints in
//! portable code. The set is a bitmask so `os_signal_wait(set)` can
//! await any of several meanings and report which arrived.
//!
//! # Platform matrix (spec `[os.signal.platform]`)
//!
//! - **Linux / macOS (here):** `sigaction` trampoline → self-pipe →
//!   drain thread. Full set. One platform seam: linux creates the pipe
//!   with `pipe2(O_CLOEXEC)`, macOS with `pipe` + two
//!   `fcntl(FD_CLOEXEC)` (no pipe2 there — the `7a77edd` widening
//!   `[os.signal.platform]` pre-authorized). The module rides the task
//!   layer's platform gate, which covers both since `7a77edd`; FreeBSD joins
//!   later (same POSIX shape, or `kqueue` `EVFILT_SIGNAL`).
//!   **An inherited mask (wolf-lang#489, wolf-lang#483).** A process inherits
//!   its signal mask across `fork` and `exec`; a job started from a
//!   shell that blocks SIGQUIT has it blocked on every thread, and a
//!   handler for it never runs (`kill -QUIT` pends forever). Masks are
//!   per thread, and a process-directed signal goes to any thread that
//!   does not block it, so `listen` has the drain thread — the one
//!   thread the runtime keeps for the program's whole life (pool
//!   workers retire) — unblock exactly the signals the program arms,
//!   and waits until it has. Every other bit of every thread's mask
//!   stays as inherited, and the runtime never touches a signal the
//!   program did not arm. The request rides the self-pipe as a control
//!   byte (`CTL_UNBLOCK`), because only a thread can change its
//!   own mask.
//! - **Windows (wolf-lang#218):** POSIX signals do not exist; the meaning
//!   abstraction maps to `SetConsoleCtrlHandler` — CTRL_C / CTRL_BREAK
//!   / CTRL_CLOSE → TERMINATE / QUIT / TERMINATE, exactly the clause's
//!   table. The console handler is the trampoline's twin with one
//!   luxury: the system runs it on a thread of its own, in normal
//!   context, so it locks the hub and enqueues directly — no self-pipe,
//!   no drain thread. A meaning the program listens for is consumed
//!   (the handler returns TRUE); one it does not is left to the
//!   console's default disposition (FALSE: the process ends, as an
//!   unhandled SIGTERM would). RELOAD (SIGHUP) and UPGRADE (SIGUSR2)
//!   have NO Windows analog for EXTERNAL delivery: a NAMED platform gap
//!   — wws reload/upgrade on Windows uses a control channel, not a
//!   signal. Self-delivery (`raise`) is a plain
//!   in-process enqueue on windows for every meaning — `kill(getpid())`
//!   has no console twin that would not also hit every process on the
//!   console (`GenerateConsoleCtrlEvent` is console-wide) — so the
//!   loopback rows and a program's own reload path work; an unlistened
//!   self-raise of TERMINATE/QUIT ends the process as Ctrl+C would
//!   (`STATUS_CONTROL_C_EXIT`), and of RELOAD/UPGRADE is dropped (there
//!   is no disposition to deliver to — the checked machine's posture).
//!
//! # Determinism (target 4 — X12; spec `[os.signal.det]`)
//!
//! A signal is external non-determinism. Under the deterministic test
//! scheduler (`--schedules`/`--replay`, `task::det`) delivery is
//! EXCLUDED from the replay stream (ruling (b)): signal arrival emits
//! NO `sched-ev` record — it is not a `pick`, not a schedule point.
//! The deterministic scheduler owns task/channel interleavings, not OS
//! signal arrival; a server's real SIGHUP is not a thing you replay.
//! Exclusion is implemented BY CONSTRUCTION here: nothing in this
//! module calls `sched_point`, so `task::det`'s recorder never sees a
//! signal. A signal WAIT still parks through `task::blocking` (its
//! block-enter/block-exit are ordinary schedule points); only the
//! external ARRIVAL is excluded. The loopback witness stays
//! deterministic because the program waits for exactly the signal it
//! raised — the OUTPUT is causally pinned even though arrival TIMING is
//! not.

use std::collections::VecDeque;
use std::sync::{Condvar, Mutex, OnceLock};
use std::time::Duration;

use crate::task::{blocking, current_scope, kill_teardown_check};

/// The meaning vocabulary — a bitmask (spec `[os.signal.set]`). The
/// four wws needs; `os_kill`'s send side and this receive side agree on
/// these, never on raw signal numbers.
pub mod meaning {
    /// Re-read configuration / drain old workers (nginx `SIGHUP`).
    pub const RELOAD: i64 = 1;
    /// Fast shutdown (`SIGTERM`).
    pub const TERMINATE: i64 = 2;
    /// Graceful shutdown after drain (`SIGQUIT`).
    pub const QUIT: i64 = 4;
    /// Binary-swap / zero-downtime upgrade (`SIGUSR2`).
    pub const UPGRADE: i64 = 8;
    /// wolf-lang#636 (wolf-lang#622): the terminal's interrupt character, Ctrl-C
    /// (`SIGINT`).
    pub const INTERRUPT: i64 = 16;
    /// wolf-lang#636: the terminal's suspend character, Ctrl-Z (`SIGTSTP`).
    pub const SUSPEND: i64 = 32;
    /// wolf-lang#636: a background process group read the terminal (`SIGTTIN`).
    pub const BG_READ: i64 = 64;
    /// wolf-lang#636: a background process group wrote to, or changed, the
    /// terminal (`SIGTTOU`).
    pub const BG_WRITE: i64 = 128;
    /// wolf-lang#636: a child stopped or ended (`SIGCHLD`).
    pub const CHILD: i64 = 256;
    /// wolf-lang#715 (wolf-lang#679): the user-defined signal wws does not take
    /// (`SIGUSR1`; `SIGUSR2` is `UPGRADE`).
    pub const USER: i64 = 512;
    /// wolf-lang#715: a timer ran out (`SIGALRM`).
    pub const ALARM: i64 = 1 << 10;
    /// wolf-lang#715 (wolf-lang#423): a write to a pipe or socket nobody reads
    /// (`SIGPIPE`).
    pub const BROKEN_PIPE: i64 = 1 << 11;
    /// wolf-lang#715: the process was asked to abort (`SIGABRT`).
    pub const ABORT: i64 = 1 << 12;
    /// wolf-lang#715: the process was continued after a stop (`SIGCONT`).
    pub const CONTINUE: i64 = 1 << 13;
    /// wolf-lang#715: the terminal's window changed size (`SIGWINCH`).
    pub const RESIZE: i64 = 1 << 14;
    /// wolf-lang#715: out-of-band data arrived on a socket (`SIGURG`).
    pub const URGENT: i64 = 1 << 15;
    /// wolf-lang#715: a virtual (user-time) timer ran out (`SIGVTALRM`).
    pub const VIRTUAL_ALARM: i64 = 1 << 16;
    /// wolf-lang#715: a profiling timer ran out (`SIGPROF`).
    pub const PROFILE_ALARM: i64 = 1 << 17;
    /// wolf-lang#715: the CPU-time limit was passed (`SIGXCPU`).
    pub const CPU_LIMIT: i64 = 1 << 18;
    /// wolf-lang#715: the file-size limit was passed (`SIGXFSZ`).
    pub const FILE_LIMIT: i64 = 1 << 19;
    /// wolf-lang#715 (wolf-lang#141), SEND only: the end no process can catch
    /// (`SIGKILL`).
    pub const KILL: i64 = 1 << 20;
    /// wolf-lang#715, SEND only: the stop no process can catch (`SIGSTOP`).
    pub const STOP: i64 = 1 << 21;
    /// wolf-lang#715, SEND only — a fault signal: a handler that returns from a
    /// real fault runs the faulting instruction again, and the runtime's
    /// stack guard owns `SIGSEGV` and `SIGBUS` (`task::stack`).
    pub const SEGMENT_FAULT: i64 = 1 << 22;
    /// wolf-lang#715, SEND only (fault): `SIGBUS`.
    pub const BUS_ERROR: i64 = 1 << 23;
    /// wolf-lang#715, SEND only (fault): `SIGFPE`.
    pub const ARITHMETIC: i64 = 1 << 24;
    /// wolf-lang#715, SEND only (fault): `SIGILL`.
    pub const ILLEGAL: i64 = 1 << 25;
    /// wolf-lang#715, SEND only (fault): `SIGTRAP`.
    pub const BREAKPOINT: i64 = 1 << 26;
    /// wolf-lang#715, SEND only (fault): `SIGSYS`.
    pub const BAD_SYSCALL: i64 = 1 << 27;
    /// The `d99d81a` four, the meanings windows maps a console event to.
    pub const V1: i64 = RELOAD | TERMINATE | QUIT | UPGRADE;
    /// Every meaning a program may listen for, ignore, put back to the
    /// default, wait for, poll and raise on itself: the twenty catchable
    /// signals (wolf-lang#715: bits 0..19).
    pub const LISTENABLE: i64 = (1 << 20) - 1;
    /// Every meaning a program may SEND (`os_signal_send`) and ask the
    /// number of (`os_signal_number`): the twenty, `KILL`, `STOP` and the
    /// six fault signals (wolf-lang#715: bits 0..27).
    pub const SENDABLE: i64 = (1 << 28) - 1;
}

/// Error codes the WIR lowering keys on (the `os.rs` `proc_code`
/// precedent). `listen`/`raise` return `OK`/`IO`; `wait` returns the
/// delivered meaning (> 0) or `-IO`.
pub mod sig_code {
    /// Success.
    pub const OK: i64 = 0;
    /// The one checkable failure row (a bad set, an install failure).
    pub const IO: i64 = 1;
    /// wolf-lang#636: a disposition this host has no analog for (windows), by
    /// name — declared by `os_signal_ignore` and `os_signal_default`.
    pub const UNSUPPORTED: i64 = 2;
}

/// How many meanings can be listened for — the self-pipe carries a
/// delivered meaning's index, `0..LISTENED_COUNT`.
pub const LISTENED_COUNT: usize = 20;

/// How many meanings there are (`SENDABLE`'s bits).
pub const MEANING_COUNT: usize = 28;

/// Every listenable meaning in canonical bit order (iteration helper);
/// a meaning is `1 << i` for its index `i` here, and the self-pipe
/// carries the index.
const MEANINGS: [i64; LISTENED_COUNT] = {
    let mut a = [0i64; LISTENED_COUNT];
    let mut i = 0;
    while i < LISTENED_COUNT {
        a[i] = 1 << i;
        i += 1;
    }
    a
};

/// A set every set-taking call accepts (wolf-lang#715, `[os.signal.set]`'s one
/// shape rule): non-empty, and every bit a listenable meaning.
#[must_use]
pub const fn listenable_set(set: i64) -> bool {
    set != 0 && set & !meaning::LISTENABLE == 0
}

/// One listenable meaning (`os_signal_raise`'s operand).
#[must_use]
pub const fn one_listenable(m: i64) -> bool {
    m > 0 && m & (m - 1) == 0 && m & !meaning::LISTENABLE == 0
}

/// One meaning of the whole table (`os_signal_send`'s and
/// `os_signal_number`'s operand).
#[must_use]
pub const fn one_sendable(m: i64) -> bool {
    m > 0 && m & (m - 1) == 0 && m & !meaning::SENDABLE == 0
}

/// What a meaning's signal does to this process (wolf-lang#636,
/// `[os.signal.disp]`): the host's default action, nothing, or the
/// trampoline (listen).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Disp {
    Default,
    Ignore,
}

/// The signal hub: the installed-meaning set and the FIFO of delivered
/// meanings awaiting waiters (plus, on unix, the self-pipe's read end
/// and the control pipe's).
struct Hub {
    /// wolf-lang#803 (`[os.proc.fork]`): atomics, because a forked child closes the
    /// ends it inherited (they are the parent's pipes) and puts its own in
    /// their place before `os_fork` returns there.
    #[cfg(unix)]
    read_fd: std::sync::atomic::AtomicI32,
    #[cfg(unix)]
    ctl_fd: std::sync::atomic::AtomicI32,
    state: Mutex<HubState>,
    cv: Condvar,
}

struct HubState {
    /// Meanings whose delivery (a `sigaction` handler; the console
    /// handler) is installed.
    installed: i64,
    /// Delivered meanings, oldest first (a coalescing edge queue).
    queue: VecDeque<i64>,
    /// wolf-lang#725 (#719, `[os.signal.wait.fd]`), wolf-lang#789 (#781): the descriptor
    /// waits parked now share ONE wake pipe, made before `main` with the
    /// hub (`__wolf_rt_signal_wait_fd_start`), so no call makes a
    /// descriptor while the program runs. Whoever moves a meaning onto the
    /// queue ([`sys::drain`], under this lock) starts a new generation and,
    /// unless the pipe holds its byte already, writes one; the byte stays
    /// until every wait registered at that generation has looked at the
    /// queue (`wake_unacked` reaches 0), and the last one to look empties
    /// the pipe. A wait blocked in `poll(2)` on its descriptor and the
    /// pipe therefore learns a meaning came, without a timer, and none
    /// takes another's wake. Until wolf-lang#789 each call made a pipe of its own,
    /// and its end could sit on a closed 0, 1 or 2 for the moment before
    /// the runtime moved it (measured at 0.2.32: `fs_fstat(1)` on another
    /// task answered ok 760,739 times in 2 s).
    #[cfg(unix)]
    wake: WakeState,
}

/// wolf-lang#789 (#781): the shared wake pipe's bookkeeping, under the hub lock.
#[cfg(unix)]
#[derive(Default)]
struct WakeState {
    /// Descriptor waits registered now.
    waiters: usize,
    /// Bumped by every move of a meaning onto the queue while a wait is
    /// registered.
    generation: u64,
    /// Waits registered at `generation` that have not looked at the queue since.
    unacked: usize,
    /// The pipe holds its byte.
    full: bool,
}

static HUB: OnceLock<Hub> = OnceLock::new();
/// Serializes the hub's making (wolf-lang#760): two first calls make one hub.
static HUB_MAKING: Mutex<()> = Mutex::new(());

/// Lazy init (pay-for-what-you-use — a program that never listens
/// carries no signal pipe and no drain thread): the first call that
/// needs it builds the hub and the platform's delivery path
/// ([`sys::init`]) — or answers the host's refusal (wolf-lang#760, wolf-lang#750:
/// a pipe or the drain thread the host would not give). Nothing is left
/// half-made that a later call cannot finish.
fn try_hub() -> std::io::Result<&'static Hub> {
    if sys::running()
        && let Some(h) = HUB.get()
    {
        return Ok(h);
    }
    let _making = HUB_MAKING
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let h = match HUB.get() {
        Some(h) => h,
        None => {
            #[cfg(unix)]
            let (read_fd, ctl_fd) = sys::make_pipes()?;
            HUB.get_or_init(move || Hub {
                #[cfg(unix)]
                read_fd: std::sync::atomic::AtomicI32::new(read_fd),
                #[cfg(unix)]
                ctl_fd: std::sync::atomic::AtomicI32::new(ctl_fd),
                state: Mutex::new(HubState {
                    installed: 0,
                    queue: VecDeque::new(),
                    #[cfg(unix)]
                    wake: WakeState::default(),
                }),
                cv: Condvar::new(),
            })
        }
    };
    sys::init(h)?;
    // wolf-lang#803 (`[os.proc.fork]`): a forked child's first drain thread
    // unblocks what the program armed; wolf-lang#1011: so does the thread made after
    // one that ended.
    #[cfg(unix)]
    sys::unblock_at_start(h);
    Ok(h)
}

/// The hub made before `main` (wolf-lang#772, wolf-lang#763, `[os.signal.hub]`):
/// the entry shim calls this (through `__wolf_rt_signal_start`) in a
/// program that names a call which makes the hub — `os_signal_listen`,
/// `os_signal_wait`, `os_signal_wait_fd` — so none of them asks the host
/// for a pipe or a thread once the program runs. `Err` is the host's
/// refusal; nothing is left half-made that a later call cannot finish.
/// Until wolf-lang#772 the hub was made by the first `listen` or `wait` and its
/// refusal panicked (an abort: the entry points cannot unwind), so a
/// process that had used its descriptors up before it first listened
/// ended there. A caller that did not start it (no compiled program is
/// one) still meets [`try_hub`] at those calls, and they answer `io`.
pub fn start() -> std::io::Result<()> {
    try_hub().map(|_| ())
}

/// wolf-lang#789 (wolf-lang#781, `[os.signal.wait.fd]`): the shared wake pipe of
/// the descriptor waits, made before `main` (through
/// `__wolf_rt_signal_wait_fd_start`, after [`start`]) in a program that
/// names `os_signal_wait_fd`, so no wait makes a descriptor while other
/// threads run — the window between `pipe` and the move off 0–2 that
/// wolf-lang#779 left (wolf-lang#781) has no time to happen in. Windows has no
/// descriptor wait. `Err` is the host's refusal.
pub fn start_wait_fd() -> std::io::Result<()> {
    try_hub()?;
    #[cfg(unix)]
    sys::make_wake()?;
    Ok(())
}

/// Enqueue a delivered meaning and wake the waiters — the console
/// handler's own step on windows (unix enqueues in [`sys::drain`]).
#[cfg(windows)]
fn deliver(h: &Hub, m: i64) {
    let mut st = h.state.lock().unwrap_or_else(|p| p.into_inner());
    st.queue.push_back(m);
    h.cv.notify_all();
}

/// The per-platform delivery path behind the hub — the WHOLE per-OS
/// surface of this module: `init` (unix: the drain thread; windows:
/// nothing to start), `listen_one` (unix: the `sigaction` trampoline
/// for the meaning's signal; windows: the one console handler), `raise`
/// (unix: `kill(getpid())`; windows: the in-process enqueue the module
/// doc explains), `settle`/`drain` (unix: wolf-lang#715's exact poll; windows:
/// nothing, its handler enqueues under the lock).
#[cfg(unix)]
mod sys {
    use super::{Hub, HubState, meaning, sig_code};
    use std::os::fd::RawFd;
    use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU8, AtomicUsize, Ordering};
    use std::sync::{Condvar, Mutex};

    /// The self-pipe write end, reachable from the async-signal
    /// handler WITHOUT a lock (an atomic load is async-signal-safe; a
    /// mutex is not). `-1` until the hub is initialized. Its bytes are
    /// delivered meanings' INDEXES (`0..LISTENED_COUNT`) and nothing
    /// else (wolf-lang#715: the unblock requests have a pipe of their own,
    /// [`CTL_PIPE_W`], because a poll now reads this one too).
    static SELF_PIPE_W: AtomicI32 = AtomicI32::new(-1);
    /// The control pipe's write end (wolf-lang#715): "drain thread, unblock the
    /// signal of the meaning whose index this byte is" (wolf-lang#483).
    /// Only the drain thread reads it — only a thread can change its
    /// own mask.
    static CTL_PIPE_W: AtomicI32 = AtomicI32::new(-1);
    /// The drain thread runs (wolf-lang#760: set after a spawn the host
    /// accepted; until then the next call to [`init`] asks again).
    static READER_UP: AtomicBool = AtomicBool::new(false);

    /// wolf-lang#715 (#691): trampolines running now, on any thread. A poll
    /// waits for this to be 0 before it reads the pipe, so a handler
    /// mid-write is not missed.
    static IN_FLIGHT: AtomicUsize = AtomicUsize::new(0);
    /// wolf-lang#715 (#691): trampolines completed since the start. A poll lets
    /// pending signals be delivered on its own thread until a round
    /// delivers none ([`settle`]).
    static DELIVERED: AtomicUsize = AtomicUsize::new(0);

    /// The meanings whose signal the drain thread has unblocked on
    /// itself, and the condvar `unblock` waits on until it has.
    static UNBLOCKED: Mutex<i64> = Mutex::new(0);
    static UNBLOCKED_CV: Condvar = Condvar::new();

    /// wolf-lang#803 (`[os.proc.fork]`): the drain thread's life, as
    /// the fork reads it — not made; made and not yet at its loop (its
    /// thread's start is running); at its loop, working; in its kernel
    /// wait (`poll`), holding nothing; claimed there by a fork (it does
    /// not go on past its wait until the fork releases it); ended. wolf-lang#1011
    /// (wolf-lang#1006): ending — in its exit path ([`reader_gone`]),
    /// where it takes locks, so a fork waits it out as it waits out a
    /// moment of work.
    static READER_STATE: AtomicU8 = AtomicU8::new(READER_NONE);
    const READER_NONE: u8 = 0;
    const READER_STARTING: u8 = 1;
    const READER_LOOPING: u8 = 2;
    const READER_POLLING: u8 = 3;
    const READER_HELD: u8 = 4;
    const READER_GONE: u8 = 5;
    const READER_ENDING: u8 = 6;
    /// The drain thread itself, for the fork's unpark.
    static READER: Mutex<Option<std::thread::Thread>> = Mutex::new(None);
    /// wolf-lang#803: a forked child's drain thread, made at its first wait or
    /// listen, unblocks the meanings the program armed before it starts
    /// work (the parent's unblocks were on the parent's thread). wolf-lang#1011: and
    /// so does a drain thread made after one that ended (what that one
    /// unblocked on itself ended with it).
    static UNBLOCK_AT_START: AtomicBool = AtomicBool::new(false);

    /// wolf-lang#803: the drain thread back from its kernel wait — on, unless a fork
    /// claimed it there; then parked, holding nothing, until the fork
    /// releases it. wolf-lang#1053 (wolf-lang#1022): the claim's own answer decides,
    /// never a second look. Until wolf-lang#1053 a claim that found the hold looked at
    /// the state again and went on unless that look read the hold too, so a
    /// release landing between the two (the next fork's hold is microseconds
    /// behind it) read as "no fork here": the thread went to work with the
    /// state still saying it was in its poll, the next fork claimed it there,
    /// and the child copied the hub lock held and waited for ever at its
    /// first use ([`fork_child_pipes`]).
    fn back_from_poll() {
        loop {
            match READER_STATE.compare_exchange(
                READER_POLLING,
                READER_LOOPING,
                Ordering::SeqCst,
                Ordering::SeqCst,
            ) {
                Ok(_) => return,
                // A fork holds the thread: park, then claim again. A release
                // that lands before the park leaves its unpark, so the park
                // returns at once.
                Err(READER_HELD) => {
                    #[cfg(test)]
                    hook::after_failed_claim();
                    #[cfg(test)]
                    hook::PARKS.fetch_add(1, Ordering::SeqCst);
                    std::thread::park();
                    #[cfg(test)]
                    hook::after_park();
                }
                // No fork's state: only this thread moves it otherwise.
                Err(_) => return,
            }
        }
    }

    /// wolf-lang#803: claim the drain thread for a fork where it holds nothing — in
    /// its kernel wait — waiting out a start or a moment of work (each
    /// bounded) first; nothing where there is no drain thread. The thread is
    /// not woken: if nothing comes it never knows. wolf-lang#1011: a thread in its
    /// exit path is waited out too (bounded: it takes three locks no one
    /// holds long).
    pub fn fork_hold() {
        let mut round = 0;
        loop {
            match READER_STATE.load(Ordering::SeqCst) {
                READER_STARTING | READER_LOOPING | READER_ENDING => {
                    crate::task::backoff(&mut round);
                }
                READER_POLLING => {
                    if READER_STATE
                        .compare_exchange(
                            READER_POLLING,
                            READER_HELD,
                            Ordering::SeqCst,
                            Ordering::SeqCst,
                        )
                        .is_ok()
                    {
                        return;
                    }
                }
                _ => return,
            }
        }
    }

    /// wolf-lang#803: the parent's side — the claim ends, and a drain thread that
    /// came back from its wait meanwhile is unparked.
    pub fn fork_release() {
        if READER_STATE
            .compare_exchange(
                READER_HELD,
                READER_POLLING,
                Ordering::SeqCst,
                Ordering::SeqCst,
            )
            .is_ok()
            && let Some(t) = READER.lock().unwrap_or_else(|p| p.into_inner()).as_ref()
        {
            t.unpark();
        }
    }

    /// wolf-lang#803: after a forked child's [`init`] made its drain thread, the
    /// armed meanings unblocked on it (once). wolf-lang#1011: likewise after the
    /// [`init`] that made a drain thread again.
    pub fn unblock_at_start(h: &Hub) {
        if UNBLOCK_AT_START.swap(false, Ordering::SeqCst) {
            unblock(super::installed(h));
        }
    }

    /// wolf-lang#803: the child's descriptors — the hub's pipes it inherited are the
    /// parent's (a byte its trampoline wrote there would be read by the
    /// parent's drain thread), so each inherited end is closed and new
    /// pipes take their place (off 0–2, as at start), the wake pipe too if
    /// the parent had made it; the queue starts empty (a meaning delivered
    /// before the fork was the parent's; the host clears the child's
    /// pending signals) and the installed set stays (the dispositions are
    /// inherited). Runs with signals blocked on the only thread there is.
    /// The child's drain thread is made at its first wait or listen (a
    /// byte its trampoline writes before then waits in its own pipe, and a
    /// poll reads the pipe itself). `Err` is the host's refusal of a pipe.
    pub fn fork_child_pipes(h: &'static Hub) -> std::io::Result<()> {
        // A trampoline in flight on a parent's thread at the fork is not
        // this process's.
        IN_FLIGHT.store(0, Ordering::SeqCst);
        let had_wake = WAKE_R.load(Ordering::SeqCst) >= 0;
        for fd in [
            h.read_fd.swap(-1, Ordering::SeqCst),
            h.ctl_fd.swap(-1, Ordering::SeqCst),
            SELF_PIPE_W.swap(-1, Ordering::SeqCst),
            CTL_PIPE_W.swap(-1, Ordering::SeqCst),
            WAKE_R.swap(-1, Ordering::SeqCst),
            WAKE_W.swap(-1, Ordering::SeqCst),
        ] {
            if fd >= 0 {
                // SAFETY: this process's copy of an end the parent shares;
                // the parent's own stays open.
                unsafe { libc::close(fd) };
            }
        }
        READER_UP.store(false, Ordering::SeqCst);
        READER_STATE.store(READER_NONE, Ordering::SeqCst);
        *READER.lock().unwrap_or_else(|p| p.into_inner()) = None;
        *UNBLOCKED.lock().unwrap_or_else(|p| p.into_inner()) = 0;
        UNBLOCK_AT_START.store(true, Ordering::SeqCst);
        {
            let mut st = h.state.lock().unwrap_or_else(|p| p.into_inner());
            st.queue.clear();
            st.wake = super::WakeState::default();
        }
        let (r, c) = make_pipes()?;
        h.read_fd.store(r, Ordering::SeqCst);
        h.ctl_fd.store(c, Ordering::SeqCst);
        if had_wake {
            make_wake()?;
        }
        Ok(())
    }

    /// A close-on-exec pipe: linux `pipe2(O_CLOEXEC)`; macOS has no
    /// pipe2, so `pipe` + two `fcntl(F_SETFD, FD_CLOEXEC)` — the exact
    /// widening `[os.signal.platform]` pre-authorized (`7a77edd`). The
    /// set-race window pipe2 closes (a concurrent fork+exec between
    /// pipe and fcntl) does not arise here: the hub initializes once,
    /// under OnceLock, before any wolf code could spawn a process off
    /// it.
    fn cloexec_pipe() -> std::io::Result<[RawFd; 2]> {
        let mut fds = [0i32; 2];
        // SAFETY: plain pipe creation; result checked.
        #[cfg(target_os = "linux")]
        let rc = unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) };
        #[cfg(not(target_os = "linux"))]
        let rc = unsafe {
            let rc = libc::pipe(fds.as_mut_ptr());
            if rc == 0 {
                libc::fcntl(fds[0], libc::F_SETFD, libc::FD_CLOEXEC);
                libc::fcntl(fds[1], libc::F_SETFD, libc::FD_CLOEXEC);
            }
            rc
        };
        if rc != 0 {
            return Err(std::io::Error::last_os_error());
        }
        // wolf-lang#779 (wolf-lang#778): never on a standard descriptor the
        // program was started without — the hub is made before `main`,
        // and a pipe on a closed 1 is a standard output that is open.
        crate::stdfd::pipe_off_std(fds)
    }

    fn set_nonblocking(fd: RawFd) {
        // SAFETY: our own fd; standard nonblocking flip.
        unsafe {
            let fl = libc::fcntl(fd, libc::F_GETFL);
            libc::fcntl(fd, libc::F_SETFL, fl | libc::O_NONBLOCK);
        }
    }

    /// Build the self-pipe and the control pipe; returns their read
    /// ends (the write ends publish through [`SELF_PIPE_W`] and
    /// [`CTL_PIPE_W`]). The self-pipe is nonblocking at BOTH ends: the
    /// handler must never block, and since wolf-lang#715 a poll reads it too and
    /// must never wait.
    pub fn make_pipes() -> std::io::Result<(RawFd, RawFd)> {
        let sig = cloexec_pipe()?;
        let ctl = match cloexec_pipe() {
            Ok(ctl) => ctl,
            Err(e) => {
                // SAFETY: the first pair is ours and published nowhere.
                unsafe {
                    libc::close(sig[0]);
                    libc::close(sig[1]);
                }
                return Err(e);
            }
        };
        set_nonblocking(sig[0]);
        set_nonblocking(sig[1]);
        set_nonblocking(ctl[1]);
        SELF_PIPE_W.store(sig[1], Ordering::Relaxed);
        CTL_PIPE_W.store(ctl[1], Ordering::Relaxed);
        Ok((sig[0], ctl[0]))
    }

    /// Whether the drain thread runs.
    pub fn running() -> bool {
        READER_UP.load(Ordering::SeqCst)
    }

    /// Spawn the one drain thread, unless it runs — or answer the
    /// host's refusal (wolf-lang#760); the hub's making serializes the callers.
    pub fn init(h: &'static Hub) -> std::io::Result<()> {
        if !READER_UP.load(Ordering::SeqCst) {
            READER_STATE.store(READER_STARTING, Ordering::SeqCst);
            if let Err(e) = std::thread::Builder::new()
                .name("wolf-signal".into())
                .spawn(move || {
                    crate::task::enter_runtime_thread();
                    #[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
                    crate::helper_rows::plant("wolf-signal");
                    reader_main(h)
                })
            {
                READER_STATE.store(READER_NONE, Ordering::SeqCst);
                return Err(e);
            }
            READER_UP.store(true, Ordering::SeqCst);
        }
        Ok(())
    }

    /// Map a single meaning bit to its platform signal number — the
    /// whole table, the eight send-only meanings included (wolf-lang#715).
    pub fn to_signal(m: i64) -> Option<i32> {
        match m {
            meaning::RELOAD => Some(libc::SIGHUP),
            meaning::TERMINATE => Some(libc::SIGTERM),
            meaning::QUIT => Some(libc::SIGQUIT),
            meaning::UPGRADE => Some(libc::SIGUSR2),
            meaning::INTERRUPT => Some(libc::SIGINT),
            meaning::SUSPEND => Some(libc::SIGTSTP),
            meaning::BG_READ => Some(libc::SIGTTIN),
            meaning::BG_WRITE => Some(libc::SIGTTOU),
            meaning::CHILD => Some(libc::SIGCHLD),
            meaning::USER => Some(libc::SIGUSR1),
            meaning::ALARM => Some(libc::SIGALRM),
            meaning::BROKEN_PIPE => Some(libc::SIGPIPE),
            meaning::ABORT => Some(libc::SIGABRT),
            meaning::CONTINUE => Some(libc::SIGCONT),
            meaning::RESIZE => Some(libc::SIGWINCH),
            meaning::URGENT => Some(libc::SIGURG),
            meaning::VIRTUAL_ALARM => Some(libc::SIGVTALRM),
            meaning::PROFILE_ALARM => Some(libc::SIGPROF),
            meaning::CPU_LIMIT => Some(libc::SIGXCPU),
            meaning::FILE_LIMIT => Some(libc::SIGXFSZ),
            meaning::KILL => Some(libc::SIGKILL),
            meaning::STOP => Some(libc::SIGSTOP),
            meaning::SEGMENT_FAULT => Some(libc::SIGSEGV),
            meaning::BUS_ERROR => Some(libc::SIGBUS),
            meaning::ARITHMETIC => Some(libc::SIGFPE),
            meaning::ILLEGAL => Some(libc::SIGILL),
            meaning::BREAKPOINT => Some(libc::SIGTRAP),
            meaning::BAD_SYSCALL => Some(libc::SIGSYS),
            _ => None,
        }
    }

    /// The signal of every meaning in `set`, for a spawn's `defaults`
    /// (wolf-lang#636): a fixed array the child's hook can walk without
    /// allocating; unused slots are 0.
    pub fn signals_of(set: i64) -> [i32; super::LISTENED_COUNT] {
        let mut out = [0i32; super::LISTENED_COUNT];
        for (i, &m) in super::MEANINGS.iter().enumerate() {
            if set & m != 0 {
                out[i] = to_signal(m).unwrap_or(0);
            }
        }
        out
    }

    /// Map a delivered signal number back to its meaning's INDEX, or
    /// `u8::MAX` for a signal no meaning is listened by. Async-signal-
    /// safe: integer compares only, called from the trampoline.
    fn index_of(sig: i32) -> u8 {
        let mut i = 0u8;
        while (i as usize) < super::LISTENED_COUNT {
            if to_signal(1i64 << i) == Some(sig) {
                return i;
            }
            i += 1;
        }
        u8::MAX
    }

    /// This thread's `errno`, which a handler must leave as it found it
    /// (signal-safety(7)): its `write` may set it.
    unsafe fn errno_slot() -> *mut libc::c_int {
        // SAFETY: the C library's per-thread errno location.
        #[cfg(any(target_os = "linux", target_os = "android"))]
        unsafe {
            libc::__errno_location()
        }
        #[cfg(not(any(target_os = "linux", target_os = "android")))]
        unsafe {
            libc::__error()
        }
    }

    /// The async-signal-safe trampoline: map the signal to its meaning's
    /// index and `write` that byte to the self-pipe. This is the ENTIRE
    /// handler — no allocation, no lock, no wolf code; two atomic
    /// counters around the write (wolf-lang#715, #691: a poll can tell a handler
    /// is mid-write and wait for it), and `errno` kept. A full
    /// (nonblocking) pipe drops the byte, which coalesces rapid
    /// repeats: standard signal semantics (real-time signals / queued
    /// siginfo are explicitly out of scope).
    extern "C" fn trampoline(sig: libc::c_int) {
        IN_FLIGHT.fetch_add(1, Ordering::SeqCst);
        let byte = index_of(sig);
        let fd = SELF_PIPE_W.load(Ordering::Relaxed);
        if byte != u8::MAX && fd >= 0 {
            // SAFETY: `write` is async-signal-safe; a single-byte write
            // to the runtime's own nonblocking pipe. The return is
            // ignored on purpose — a full pipe (EAGAIN) drops,
            // coalescing. errno is saved and put back around it.
            unsafe {
                let slot = errno_slot();
                let saved = *slot;
                libc::write(fd, (&raw const byte).cast(), 1);
                *slot = saved;
            }
        }
        DELIVERED.fetch_add(1, Ordering::SeqCst);
        IN_FLIGHT.fetch_sub(1, Ordering::SeqCst);
    }

    /// Move every byte the self-pipe holds onto the queue, under the
    /// hub lock the caller holds; true when one moved. The pipe is
    /// nonblocking, so this never waits. Every reader of the pipe — the
    /// drain thread and each poll — reads it only here, under the lock,
    /// so the queue keeps the pipe's order and no byte is between the
    /// pipe and the queue while another reader looks (wolf-lang#715, #691).
    pub fn drain(h: &Hub, st: &mut HubState) -> bool {
        let mut buf = [0u8; 64];
        let mut moved = false;
        loop {
            // SAFETY: valid nonblocking read end; buffer live and sized.
            let n = unsafe {
                libc::read(
                    h.read_fd.load(Ordering::Relaxed),
                    buf.as_mut_ptr().cast(),
                    buf.len(),
                )
            };
            if n <= 0 {
                if n < 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                    continue;
                }
                break; // EAGAIN: empty (or the write end gone)
            }
            for &b in &buf[..n as usize] {
                if (b as usize) < super::LISTENED_COUNT {
                    st.queue.push_back(1i64 << b);
                    moved = true;
                }
            }
        }
        // wolf-lang#771: whoever drains (the drain thread, a poll, a descriptor
        // wait) wakes every wait, so a meaning another thread's look moved
        // onto the queue is never left unseen.
        if moved {
            wake_all(h, st);
        }
        moved
    }

    /// Wake every wait parked on the hub, under the hub lock the caller
    /// holds: each `os_signal_wait` on the condvar (wolf-lang#771: it has no timer)
    /// and, wolf-lang#725 (`[os.signal.wait.fd]`), each descriptor wait, through
    /// the shared wake pipe (wolf-lang#789, #781: one byte a generation; a full
    /// pipe already holds a byte, which is all a wake is). wolf-lang#1011: a drain
    /// thread's end wakes them too ([`reader_gone`]).
    fn wake_all(h: &Hub, st: &mut HubState) {
        h.cv.notify_all();
        if st.wake.waiters > 0 {
            st.wake.generation += 1;
            st.wake.unacked = st.wake.waiters;
            let w = WAKE_W.load(Ordering::Relaxed);
            if !st.wake.full && w >= 0 {
                let one = 1u8;
                // SAFETY: a one-byte write to the runtime's own nonblocking
                // pipe, under the lock every reader of its state holds.
                unsafe { libc::write(w, (&raw const one).cast(), 1) };
                st.wake.full = true;
            }
        }
    }

    /// wolf-lang#789 (#781): the shared wake pipe's ends (read, write), `-1` until
    /// made: before `main` in a program that names `os_signal_wait_fd`
    /// ([`make_wake`], through `__wolf_rt_signal_wait_fd_start`), else by
    /// the first descriptor wait of a runtime nothing started.
    static WAKE_R: AtomicI32 = AtomicI32::new(-1);
    static WAKE_W: AtomicI32 = AtomicI32::new(-1);
    static WAKE_MAKING: Mutex<()> = Mutex::new(());

    /// wolf-lang#789 (#781): make the shared wake pipe unless it is made — both
    /// ends nonblocking, close-on-exec and off 0–2 ([`cloexec_pipe`]).
    /// Made before `main`, nothing else runs while its end is on a closed
    /// 0, 1 or 2; `Err` is the host's refusal.
    pub fn make_wake() -> std::io::Result<RawFd> {
        let _one = WAKE_MAKING.lock().unwrap_or_else(|p| p.into_inner());
        let r = WAKE_R.load(Ordering::Acquire);
        if r >= 0 {
            return Ok(r);
        }
        let p = cloexec_pipe()?;
        set_nonblocking(p[0]);
        set_nonblocking(p[1]);
        WAKE_W.store(p[1], Ordering::Release);
        WAKE_R.store(p[0], Ordering::Release);
        Ok(p[0])
    }

    /// wolf-lang#789: a registered wait has looked at the queue at the current
    /// generation; the last of a generation's waits empties the pipe and
    /// tells the others, parked in [`wait_fd`]'s condvar wait, to poll.
    fn ack(h: &Hub, st: &mut HubState, seen: &mut u64) {
        if *seen == st.wake.generation {
            return;
        }
        *seen = st.wake.generation;
        st.wake.unacked = st.wake.unacked.saturating_sub(1);
        if st.wake.unacked == 0 && st.wake.full {
            let r = WAKE_R.load(Ordering::Relaxed);
            let mut buf = [0u8; 16];
            // SAFETY: our own nonblocking pipe; emptied, it answers
            // EAGAIN.
            while unsafe { libc::read(r, buf.as_mut_ptr().cast(), buf.len()) } > 0 {}
            st.wake.full = false;
            h.cv.notify_all();
        }
    }

    /// wolf-lang#789: a wait leaves the shared pipe's bookkeeping.
    fn deregister(h: &Hub, st: &mut HubState, seen: &mut u64) {
        ack(h, st, seen);
        st.wake.waiters = st.wake.waiters.saturating_sub(1);
    }

    /// wolf-lang#725 (#719, `[os.signal.wait.fd]`): park until a meaning in
    /// `want` is queued (answered, taken off the queue) or the file `h`
    /// names has something to read (0; nothing is read). wolf-lang#804 (#795):
    /// the one-descriptor case of [`wait_fds`] with no deadline, its
    /// answers and rows unchanged. Codes are `sig_code`'s, negated.
    pub fn wait_fd(h_fd: i64, want: i64) -> i64 {
        match wait_fds(&[h_fd], want, -1) {
            Ok((-1, m)) => m,
            Ok(_) => 0,
            Err(c) => -c,
        }
    }

    /// wolf-lang#804 (#795, `[os.signal.wait.fds]`): park until a meaning in
    /// `want` is queued — `(-1, m)`, taken off the queue — or one of the
    /// files `handles` names has something to read (a byte, the end of
    /// input, a hang-up) — `(i, 0)`, the lowest such index, nothing read
    /// — or `deadline_ms` passes — `(-1, 0)`. A meaning wins when both
    /// are ready. `deadline_ms` 0 looks once and never parks; -1 never
    /// passes. The wait is `poll(2)` on the descriptors (duplicates held
    /// for the wait) and the shared wake pipe (wolf-lang#789, #781: made before
    /// `main`, [`make_wake`]), registered in the hub under its lock
    /// BEFORE the queue is looked at for the last time, so a meaning
    /// queued after that look writes the pipe and none is missed. With
    /// no deadline and no scope that can be killed the poll has no
    /// timeout: an idle wait wakes for nothing. Inside such a scope it
    /// looks for a kill every 100 ms (the teardown point `os_signal_wait`
    /// is). `Err` is a `sig_code`: a closed or forged handle, a hub or
    /// pipe the host will not give, a poll the host refuses — `IO`.
    pub fn wait_fds(handles: &[i64], want: i64, deadline_ms: i64) -> Result<(i64, i64), i64> {
        use std::os::fd::AsRawFd as _;
        use std::time::{Duration, Instant};
        let mut files = Vec::with_capacity(handles.len());
        let mut write = Vec::with_capacity(handles.len());
        for &h in handles {
            // wolf-lang#848 (#818, `[os.signal.wait.write]`): bit 62 asks whether the
            // handle in the other bits takes a write; a negative element
            // names no handle (`io`, as before).
            let (base, w) = super::split_write_interest(h);
            let Some(f) = crate::fs::dup_of(base) else {
                return Err(sig_code::IO);
            };
            files.push(f);
            write.push(w);
        }
        let fds: Vec<RawFd> = files.iter().map(|f| f.as_raw_fd()).collect();
        // wolf-lang#1484: macOS's poll does not report a named FIFO's end.
        let fifo = fds
            .iter()
            .zip(&write)
            .any(|(&fd, &w)| !w && crate::ready::end_unseen_by_poll(fd));
        // wolf-lang#760 (wolf-lang#750): a park asks the host for nothing it can
        // refuse with an abort — a hub or a wake pipe the host will not
        // give (a process at its descriptor limit) is `io`. wolf-lang#789: in a
        // compiled program both are made before `main`, so this asks for
        // nothing; only a runtime nothing started makes the pipe here.
        let Ok(h) = super::try_hub() else {
            return Err(sig_code::IO);
        };
        let Ok(wake) = make_wake() else {
            return Err(sig_code::IO);
        };
        let end = u64::try_from(deadline_ms)
            .ok()
            .map(|ms| Instant::now() + Duration::from_millis(ms));
        // The time left before the deadline: `None` for none, a zero
        // duration once it has passed.
        let left = || end.map(|e| e.saturating_duration_since(Instant::now()));
        let out = crate::task::blocking(|| {
            let scope = crate::task::current_scope();
            let mut registered = false;
            let mut seen = 0u64;
            let mut remade = false;
            loop {
                settle(super::installed(h));
                let mut st = h.state.lock().unwrap_or_else(|p| p.into_inner());
                drain(h, &mut st);
                if registered {
                    ack(h, &mut st, &mut seen);
                }
                if let Some(m) = super::take(&mut st, want) {
                    if registered {
                        deregister(h, &mut st, &mut seen);
                    }
                    return Ok((-1, m));
                }
                // wolf-lang#804: the deadline 0 — one look at the descriptors and
                // no park, so no registration (nothing waits for a wake).
                if left() == Some(Duration::ZERO) && !registered {
                    drop(st);
                    return match wait_many(&fds, &write, fifo, wake, 0) {
                        Ok((Some(i), _)) => {
                            settle(super::installed(h));
                            let mut st = h.state.lock().unwrap_or_else(|p| p.into_inner());
                            drain(h, &mut st);
                            Ok(super::take(&mut st, want).map_or((i as i64, 0), |m| (-1, m)))
                        }
                        Ok((None, _)) => Ok((-1, 0)),
                        Err(e) if e == libc::EINTR || e == libc::EAGAIN => Ok((-1, 0)),
                        Err(_) => Err(sig_code::IO),
                    };
                }
                if !registered {
                    st.wake.waiters += 1;
                    seen = st.wake.generation;
                    registered = true;
                }
                // wolf-lang#1011 (wolf-lang#1006): no park without the drain thread,
                // the one mover of a signal's byte while this wait sleeps in
                // its poll. One that ended is made again, once a call (read
                // under the lock its end clears READER_UP under; registered
                // first, so an end after this look wakes the poll); gone
                // again, the wait is `io`.
                if !running() {
                    drop(st);
                    if remade || super::try_hub().is_err() {
                        let mut st = h.state.lock().unwrap_or_else(|p| p.into_inner());
                        deregister(h, &mut st, &mut seen);
                        return Err(sig_code::IO);
                    }
                    remade = true;
                    continue;
                }
                // The pipe still holds the byte of a generation this wait
                // has looked at: the waits that have not will empty it.
                // Until then a poll would answer at once, so wait for the
                // last of them (or a new generation, or the deadline) on
                // the hub's condvar.
                let mut timed_out = false;
                while st.wake.full && st.wake.generation == seen {
                    let cap = match (left(), scope.as_ref()) {
                        (Some(d), Some(_)) => Some(d.min(Duration::from_millis(100))),
                        (Some(d), None) => Some(d),
                        (None, Some(_)) => Some(Duration::from_millis(100)),
                        (None, None) => None,
                    };
                    if scope.as_ref().is_some_and(|s| s.is_killed()) {
                        break;
                    }
                    if left() == Some(Duration::ZERO) {
                        timed_out = true;
                        break;
                    }
                    st = match cap {
                        Some(d) => {
                            h.cv.wait_timeout(st, d)
                                .unwrap_or_else(|p| p.into_inner())
                                .0
                        }
                        None => h.cv.wait(st).unwrap_or_else(|p| p.into_inner()),
                    };
                }
                if st.wake.generation != seen {
                    continue;
                }
                if let Some(s) = scope.as_ref()
                    && s.is_killed()
                {
                    deregister(h, &mut st, &mut seen);
                    drop(st);
                    crate::task::kill_teardown_check(s);
                    return Err(sig_code::IO);
                }
                if timed_out {
                    deregister(h, &mut st, &mut seen);
                    return Ok((-1, 0));
                }
                drop(st);
                // The poll's timeout: the time left, capped at the kill
                // look's 100 ms inside a scope that can be killed; -1
                // (none) with neither.
                let timeout = match (left(), scope.is_some()) {
                    (Some(d), true) => d.min(Duration::from_millis(100)),
                    (Some(d), false) => d,
                    (None, true) => Duration::from_millis(100),
                    (None, false) => Duration::MAX,
                };
                let timeout = if timeout == Duration::MAX {
                    -1
                } else {
                    // Rounded UP to whole ms, so a wake never comes early.
                    i32::try_from(timeout.as_micros().div_ceil(1000)).unwrap_or(i32::MAX)
                };
                let ready = match wait_many(&fds, &write, fifo, wake, timeout) {
                    Ok((ready, _woke)) => ready,
                    Err(e) if e == libc::EINTR || e == libc::EAGAIN => continue,
                    Err(_) => {
                        let mut st = h.state.lock().unwrap_or_else(|p| p.into_inner());
                        deregister(h, &mut st, &mut seen);
                        return Err(sig_code::IO);
                    }
                };
                if let Some(i) = ready {
                    // One more look: a meaning that came with the input
                    // wins (the clause's order).
                    settle(super::installed(h));
                    let mut st = h.state.lock().unwrap_or_else(|p| p.into_inner());
                    drain(h, &mut st);
                    deregister(h, &mut st, &mut seen);
                    return Ok(super::take(&mut st, want).map_or((i as i64, 0), |m| (-1, m)));
                }
                if left() == Some(Duration::ZERO) {
                    // The deadline: one last look at the queue.
                    settle(super::installed(h));
                    let mut st = h.state.lock().unwrap_or_else(|p| p.into_inner());
                    drain(h, &mut st);
                    deregister(h, &mut st, &mut seen);
                    return Ok(super::take(&mut st, want).map_or((-1, 0), |m| (-1, m)));
                }
                // A wake (or the kill look's timeout): the next pass acks
                // the generation and looks at the queue.
            }
        });
        drop(files);
        out
    }

    /// wolf-lang#1102 (`[os.ready.wait]`, `[os.ready.set]`): the meaning half of the
    /// one wait, around a `look` the caller owns — `look(wake, timeout_ms)`
    /// parks at most `timeout_ms` (-1: no limit; 0: never) until something
    /// it watches is ready or `wake` (when given) has a byte, and answers
    /// what was ready (`Some`) or nothing (`None`); `Err` is the errno.
    /// Answers `(what was ready, the meaning taken or 0)`, both in one
    /// return: a wait that takes a meaning looks once more without parking,
    /// and a wait woken by its entries takes a meaning that came with them.
    /// `want` 0 asks for no meaning: no hub and no pipe are asked for, and
    /// `look` is never given the pipe. Otherwise the registration is
    /// [`wait_fds`]'s, unchanged: the wait registered with the hub under
    /// its lock before the queue's last look, so a meaning queued after it
    /// writes the pipe and ends the park, and a pipe still full of a
    /// generation this wait has seen is waited out on the condvar. Inside a
    /// scope that can be killed the park is at most 100 ms, and a kill ends
    /// the wait (`Err(0)`). `Err(0)` is also a hub or pipe the host will not
    /// give: a refusal with no number of its own.
    pub fn wait_looking<T>(
        want: i64,
        deadline_ms: i64,
        mut look: impl FnMut(Option<RawFd>, i32) -> Result<Option<T>, i32>,
    ) -> Result<(Option<T>, i64), i32> {
        use std::time::{Duration, Instant};
        let end = u64::try_from(deadline_ms)
            .ok()
            .map(|ms| Instant::now() + Duration::from_millis(ms));
        let left = move || end.map(|e| e.saturating_duration_since(Instant::now()));
        // Rounded UP to whole ms, so a wake never comes early.
        let ms_of = |d: Duration| i32::try_from(d.as_micros().div_ceil(1000)).unwrap_or(i32::MAX);
        let retry = |e: i32| e == libc::EINTR || e == libc::EAGAIN;
        // One look that never parks, past an interruption.
        fn now<T>(
            look: &mut impl FnMut(Option<RawFd>, i32) -> Result<Option<T>, i32>,
            wake: Option<RawFd>,
        ) -> Result<Option<T>, i32> {
            loop {
                match look(wake, 0) {
                    Err(e) if e == libc::EINTR || e == libc::EAGAIN => {}
                    r => return r,
                }
            }
        }
        if want == 0 {
            return crate::task::blocking(move || {
                let scope = crate::task::current_scope();
                loop {
                    if let Some(s) = scope.as_ref()
                        && s.is_killed()
                    {
                        crate::task::kill_teardown_check(s);
                        return Err(0);
                    }
                    let timeout = match (left(), scope.is_some()) {
                        (Some(d), true) => ms_of(d.min(Duration::from_millis(100))),
                        (Some(d), false) => ms_of(d),
                        (None, true) => 100,
                        (None, false) => -1,
                    };
                    match look(None, timeout) {
                        Ok(Some(r)) => return Ok((Some(r), 0)),
                        Ok(None) => {}
                        Err(e) if retry(e) => {}
                        Err(e) => return Err(e),
                    }
                    if left() == Some(Duration::ZERO) {
                        return Ok((None, 0));
                    }
                }
            });
        }
        let Ok(h) = super::try_hub() else {
            return Err(0);
        };
        let Ok(wake) = make_wake() else {
            return Err(0);
        };
        crate::task::blocking(move || {
            let scope = crate::task::current_scope();
            let mut registered = false;
            let mut seen = 0u64;
            let mut remade = false;
            loop {
                settle(super::installed(h));
                let mut st = h.state.lock().unwrap_or_else(|p| p.into_inner());
                drain(h, &mut st);
                if registered {
                    ack(h, &mut st, &mut seen);
                }
                if let Some(m) = super::take(&mut st, want) {
                    if registered {
                        deregister(h, &mut st, &mut seen);
                    }
                    drop(st);
                    // The meaning does not hide the entries: one more look.
                    return Ok((now(&mut look, Some(wake))?, m));
                }
                if left() == Some(Duration::ZERO) && !registered {
                    // The deadline 0: one look and no park.
                    drop(st);
                    let ready = now(&mut look, Some(wake))?;
                    settle(super::installed(h));
                    let mut st = h.state.lock().unwrap_or_else(|p| p.into_inner());
                    drain(h, &mut st);
                    return Ok((ready, super::take(&mut st, want).unwrap_or(0)));
                }
                if !registered {
                    st.wake.waiters += 1;
                    seen = st.wake.generation;
                    registered = true;
                }
                // wolf-lang#1011's rule (`wait_fds`): no park without the drain thread.
                if !running() {
                    drop(st);
                    if remade || super::try_hub().is_err() {
                        let mut st = h.state.lock().unwrap_or_else(|p| p.into_inner());
                        deregister(h, &mut st, &mut seen);
                        return Err(0);
                    }
                    remade = true;
                    continue;
                }
                let mut timed_out = false;
                while st.wake.full && st.wake.generation == seen {
                    let cap = match (left(), scope.as_ref()) {
                        (Some(d), Some(_)) => Some(d.min(Duration::from_millis(100))),
                        (Some(d), None) => Some(d),
                        (None, Some(_)) => Some(Duration::from_millis(100)),
                        (None, None) => None,
                    };
                    if scope.as_ref().is_some_and(|s| s.is_killed()) {
                        break;
                    }
                    if left() == Some(Duration::ZERO) {
                        timed_out = true;
                        break;
                    }
                    st = match cap {
                        Some(d) => {
                            h.cv.wait_timeout(st, d)
                                .unwrap_or_else(|p| p.into_inner())
                                .0
                        }
                        None => h.cv.wait(st).unwrap_or_else(|p| p.into_inner()),
                    };
                }
                if st.wake.generation != seen {
                    continue;
                }
                if let Some(s) = scope.as_ref()
                    && s.is_killed()
                {
                    deregister(h, &mut st, &mut seen);
                    drop(st);
                    crate::task::kill_teardown_check(s);
                    return Err(0);
                }
                if timed_out {
                    deregister(h, &mut st, &mut seen);
                    drop(st);
                    return Ok((now(&mut look, Some(wake))?, 0));
                }
                drop(st);
                let timeout = match (left(), scope.is_some()) {
                    (Some(d), true) => ms_of(d.min(Duration::from_millis(100))),
                    (Some(d), false) => ms_of(d),
                    (None, true) => 100,
                    (None, false) => -1,
                };
                let ready = match look(Some(wake), timeout) {
                    Ok(r) => r,
                    Err(e) if retry(e) => continue,
                    Err(e) => {
                        let mut st = h.state.lock().unwrap_or_else(|p| p.into_inner());
                        deregister(h, &mut st, &mut seen);
                        return Err(e);
                    }
                };
                if ready.is_some() || left() == Some(Duration::ZERO) {
                    // A meaning that came with the entries, or the
                    // deadline's last look at the queue.
                    settle(super::installed(h));
                    let mut st = h.state.lock().unwrap_or_else(|p| p.into_inner());
                    drain(h, &mut st);
                    deregister(h, &mut st, &mut seen);
                    return Ok((ready, super::take(&mut st, want).unwrap_or(0)));
                }
                // A wake (or the kill look's timeout): the next pass acks
                // the generation and looks at the queue.
            }
        })
    }

    /// wolf-lang#725: wait until one of `fds` has something to read or `wake` has
    /// a byte (or `timeout_ms` passes; -1 never), answering (the lowest
    /// ready index, wake). `poll(2)` first; where the host's poll refuses
    /// a descriptor — macOS answers `POLLNVAL` for a terminal opened by
    /// path (`/dev/tty`), measured black-box, where `select(2)` on the
    /// same descriptor works — `select(2)`, for descriptors under
    /// `FD_SETSIZE`. `Err` is the `errno`. wolf-lang#804 (#795): over several
    /// descriptors (it took one). wolf-lang#848 (#818, `[os.signal.wait.write]`):
    /// `write[i]` asks whether `fds[i]` takes a write (`POLLOUT`; select's
    /// write set) instead of whether it has something to read; a reader
    /// gone (`POLLERR`, `POLLHUP`) answers ready, and the write its error.
    /// wolf-lang#1484: `fifo`, one of the reads is a FIFO whose end the host's
    /// poll does not report (macOS), parks as `crate::ready` parks.
    pub fn wait_many(
        fds: &[RawFd],
        write: &[bool],
        fifo: bool,
        wake: RawFd,
        timeout_ms: i32,
    ) -> Result<(Option<usize>, bool), i32> {
        let errno = || {
            std::io::Error::last_os_error()
                .raw_os_error()
                .unwrap_or(libc::EIO)
        };
        if fifo {
            let asked: Vec<(RawFd, libc::c_short)> = fds
                .iter()
                .zip(write)
                .map(|(&fd, &w)| (fd, if w { libc::POLLOUT } else { libc::POLLIN }))
                .chain(std::iter::once((wake, libc::POLLIN)))
                .collect();
            let seen = crate::ready::look_many(&asked, true, timeout_ms)?;
            let ready = seen[..fds.len()].iter().position(|&r| r != 0);
            return Ok((ready, seen[fds.len()] != 0));
        }
        let mut pfds: Vec<libc::pollfd> = fds
            .iter()
            .zip(write.iter().copied())
            .chain(std::iter::once((&wake, false)))
            .map(|(&fd, w)| libc::pollfd {
                fd,
                events: if w { libc::POLLOUT } else { libc::POLLIN },
                revents: 0,
            })
            .collect();
        let n = pfds.len();
        // SAFETY: `n` live pollfds.
        if unsafe { libc::poll(pfds.as_mut_ptr(), n as libc::nfds_t, timeout_ms) } < 0 {
            return Err(errno());
        }
        if pfds[..n - 1]
            .iter()
            .all(|p| p.revents & libc::POLLNVAL == 0)
        {
            let ready = pfds[..n - 1].iter().position(|p| p.revents != 0);
            return Ok((ready, pfds[n - 1].revents != 0));
        }
        let limit = libc::FD_SETSIZE as i64;
        if fds
            .iter()
            .chain(std::iter::once(&wake))
            .any(|&fd| i64::from(fd) >= limit)
        {
            return Err(libc::EBADF);
        }
        // SAFETY: a zeroed fd_set filled by FD_ZERO/FD_SET with
        // descriptors under FD_SETSIZE; a timeval or none.
        unsafe {
            let mut set: libc::fd_set = std::mem::zeroed();
            let mut wset: libc::fd_set = std::mem::zeroed();
            libc::FD_ZERO(&mut set);
            libc::FD_ZERO(&mut wset);
            let mut top = wake;
            for (&fd, &w) in fds
                .iter()
                .zip(write)
                .chain(std::iter::once((&wake, &false)))
            {
                if w {
                    libc::FD_SET(fd, &mut wset);
                } else {
                    libc::FD_SET(fd, &mut set);
                }
                top = top.max(fd);
            }
            // `suseconds_t` is i64 on linux and i32 on macOS: the conversion
            // is a no-op on one host and a widening on the other.
            #[allow(clippy::useless_conversion)]
            let mut tv = libc::timeval {
                tv_sec: (timeout_ms.max(0) / 1000).into(),
                tv_usec: ((timeout_ms.max(0) % 1000) * 1000).into(),
            };
            let tvp = if timeout_ms < 0 {
                std::ptr::null_mut()
            } else {
                &raw mut tv
            };
            let n = libc::select(top + 1, &mut set, &mut wset, std::ptr::null_mut(), tvp);
            if n < 0 {
                return Err(errno());
            }
            let ready = fds.iter().zip(write).position(|(&fd, &w)| {
                if w {
                    libc::FD_ISSET(fd, &wset)
                } else {
                    libc::FD_ISSET(fd, &set)
                }
            });
            Ok((ready, libc::FD_ISSET(wake, &set)))
        }
    }

    /// wolf-lang#715 (#691, `[os.signal.poll]`): before a poll or a wait reads
    /// the pipe, let every signal of a listened meaning that is still
    /// PENDING for this process be delivered — on this thread, now —
    /// and wait out a trampoline running on another. POSIX
    /// `pthread_sigmask`: "if there are any pending unblocked signals
    /// after the call, at least one of those signals shall be delivered
    /// before the call returns". Measured on linux, a call that leaves
    /// the mask as it was delivers nothing, so the listened signals are
    /// first BLOCKED on this thread and then UNBLOCKED — the second call
    /// changes the mask, and a pending one is delivered before it
    /// returns — and the mask is put back as found; repeated until a
    /// round delivers nothing (bounded: a flood of signals must not
    /// hold a poll forever).
    pub fn settle(installed: i64) {
        let mut set_has = false;
        // SAFETY: a zeroed sigset filled by sigemptyset/sigaddset; the
        // mask is this thread's own, put back exactly as found.
        unsafe {
            let mut set: libc::sigset_t = std::mem::zeroed();
            libc::sigemptyset(&mut set);
            for &m in &super::MEANINGS {
                if installed & m != 0
                    && let Some(sig) = to_signal(m)
                {
                    libc::sigaddset(&mut set, sig);
                    set_has = true;
                }
            }
            if set_has {
                for _ in 0..64 {
                    let before = DELIVERED.load(Ordering::SeqCst);
                    let mut old: libc::sigset_t = std::mem::zeroed();
                    libc::pthread_sigmask(libc::SIG_BLOCK, &set, &mut old);
                    libc::pthread_sigmask(libc::SIG_UNBLOCK, &set, std::ptr::null_mut());
                    libc::pthread_sigmask(libc::SIG_SETMASK, &old, std::ptr::null_mut());
                    if DELIVERED.load(Ordering::SeqCst) == before {
                        break;
                    }
                }
            }
        }
        let mut spins = 0u32;
        while IN_FLIGHT.load(Ordering::SeqCst) != 0 {
            spins += 1;
            if spins < 128 {
                std::hint::spin_loop();
            } else {
                std::thread::yield_now();
            }
        }
    }

    /// Block every signal on this thread, for the rest of its life.
    #[cfg(target_os = "macos")]
    pub fn block_all() {
        // SAFETY: a zeroed set filled by the host; this thread's own mask.
        unsafe {
            let mut all: libc::sigset_t = std::mem::zeroed();
            libc::sigfillset(&mut all);
            libc::pthread_sigmask(libc::SIG_SETMASK, &all, std::ptr::null_mut());
        }
    }

    /// The drain thread: wait (`poll(2)`, no lock held) until the
    /// self-pipe or the control pipe has a byte; move the self-pipe's
    /// onto the queue under the hub lock ([`drain`]) and wake waiters;
    /// carry out the control pipe's unblock requests. NORMAL thread
    /// context — locks, allocates, everything the handler cannot. The
    /// sanctioned "dedicated thread" shape (the reactor thread's twin).
    fn reader_main(h: &'static Hub) {
        *READER.lock().unwrap_or_else(|p| p.into_inner()) = Some(std::thread::current());
        #[cfg(test)]
        // SAFETY: pthread_self has no preconditions.
        hook::READER_PTHREAD.store(unsafe { libc::pthread_self() } as usize, Ordering::SeqCst);
        #[cfg(test)]
        hook::STARTS.fetch_add(1, Ordering::SeqCst);
        READER_STATE.store(READER_LOOPING, Ordering::SeqCst);
        reader_loop(h);
        reader_gone(h);
    }

    /// wolf-lang#1011: the one poll(2) failure the host names a moment's shortage
    /// (the kernel could not allocate its tables): linux's ENOMEM; macOS's
    /// and the BSDs' EAGAIN. Linux's poll never answers EAGAIN — on linux
    /// that errno is a futex's, the very one wolf-lang#1006 read by mistake —
    /// so it is not retried there.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    const POLL_SHORT: libc::c_int = libc::ENOMEM;
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    const POLL_SHORT: libc::c_int = libc::EAGAIN;

    /// wolf-lang#1011 (wolf-lang#1006): the drain thread's end is never silent.
    /// Until wolf-lang#1011 it left READER_UP true, so [`super::try_hub`] never made
    /// another, and every later `os_signal_wait` parked for ever (pelt#98).
    /// Now, in order: the state says ending (a fork waits it out, since
    /// this takes locks); what it unblocked on itself is forgotten, and the
    /// next thread unblocks the armed meanings again; READER_UP is cleared
    /// under the hub lock (a wait reads it there before it parks, so none
    /// misses the wake), every parked wait is woken, and each makes the
    /// thread again ([`super::wait`], [`wait_fds`]); the state says gone
    /// unless a new thread has already started (its state is its own).
    fn reader_gone(h: &'static Hub) {
        READER_STATE.store(READER_ENDING, Ordering::SeqCst);
        *READER.lock().unwrap_or_else(|p| p.into_inner()) = None;
        *UNBLOCKED.lock().unwrap_or_else(|p| p.into_inner()) = 0;
        UNBLOCK_AT_START.store(true, Ordering::SeqCst);
        {
            let mut st = h.state.lock().unwrap_or_else(|p| p.into_inner());
            READER_UP.store(false, Ordering::SeqCst);
            wake_all(h, &mut st);
        }
        let _ = READER_STATE.compare_exchange(
            READER_ENDING,
            READER_GONE,
            Ordering::SeqCst,
            Ordering::SeqCst,
        );
    }

    /// The drain thread's loop. It returns only where the hub cannot go on
    /// through it — a poll(2) failure but an interruption and the host's
    /// shortage ([`POLL_SHORT`]), or one of its own pipes' write ends gone
    /// (never closed in a live process) — and [`reader_gone`] then says so.
    fn reader_loop(h: &'static Hub) {
        let read_fd = h.read_fd.load(Ordering::Relaxed);
        let ctl_fd = h.ctl_fd.load(Ordering::Relaxed);
        let mut fds = [
            libc::pollfd {
                fd: read_fd,
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: ctl_fd,
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        loop {
            fds[0].revents = 0;
            fds[1].revents = 0;
            // wolf-lang#803 (`[os.proc.fork]`): in the kernel's wait the thread holds
            // nothing, so a fork may claim it there without waking it.
            READER_STATE.store(READER_POLLING, Ordering::SeqCst);
            // SAFETY: two live pollfds; no timeout.
            let n = unsafe { libc::poll(fds.as_mut_ptr(), 2, -1) };
            #[cfg(test)]
            let n = hook::poll_answer(n);
            // wolf-lang#1011 (wolf-lang#1006): the poll's own errno, read before
            // anything else runs. `back_from_poll` can park this thread for
            // a fork's hold, and the park's futex writes errno (EAGAIN when
            // `fork_release`'s unpark lands between std's parker state
            // change and its FUTEX_WAIT): read after it, a poll a SIGCHLD
            // interrupted looked fatal, and the thread ended.
            let err = if n < 0 {
                std::io::Error::last_os_error().raw_os_error()
            } else {
                None
            };
            back_from_poll();
            #[cfg(test)]
            hook::at_work();
            if n < 0 {
                match err {
                    Some(libc::EINTR) => {}
                    // The host's poll(2) could not allocate its tables — a
                    // moment's shortage, so the thread waits a moment and
                    // polls again ([`POLL_SHORT`]).
                    Some(e) if e == POLL_SHORT => {
                        std::thread::sleep(std::time::Duration::from_millis(1));
                    }
                    _ => return,
                }
                continue;
            }
            if fds[1].revents != 0 {
                let mut buf = [0u8; 64];
                // SAFETY: the control pipe's read end is readable.
                let k = unsafe { libc::read(ctl_fd, buf.as_mut_ptr().cast(), buf.len()) };
                if k == 0 {
                    return; // its write end gone
                }
                if k > 0 {
                    for &b in &buf[..k as usize] {
                        unblock_here(1i64 << b);
                    }
                }
            }
            if fds[0].revents != 0 {
                let mut st = h.state.lock().unwrap_or_else(|p| p.into_inner());
                if drain(h, &mut st) {
                    h.cv.notify_all();
                }
                if fds[0].revents & libc::POLLIN == 0 {
                    return; // a hang-up or an error on its own pipe
                }
            }
        }
    }

    /// On the drain thread: unblock the meaning's signal on THIS thread
    /// (the only mask a thread can change is its own), then publish it.
    /// A signal already pending process-wide is delivered to the
    /// trampoline as soon as it is unblocked, so nothing sent while it
    /// was blocked is lost.
    fn unblock_here(m: i64) {
        if let Some(sig) = to_signal(m) {
            // SAFETY: a zeroed sigset filled by sigemptyset/sigaddset; the
            // old-mask pointer is null.
            unsafe {
                let mut set: libc::sigset_t = std::mem::zeroed();
                libc::sigemptyset(&mut set);
                libc::sigaddset(&mut set, sig);
                libc::pthread_sigmask(libc::SIG_UNBLOCK, &set, std::ptr::null_mut());
            }
        }
        let mut done = UNBLOCKED.lock().unwrap_or_else(|p| p.into_inner());
        *done |= m;
        UNBLOCKED_CV.notify_all();
    }

    /// Have the drain thread unblock the signals of `armed` (only
    /// those), and return once it has: after `listen` returns, a signal
    /// the program armed reaches it whatever mask the process
    /// inherited. Each meaning is asked for once; the ask is one byte on
    /// the control pipe.
    pub fn unblock(armed: i64) {
        let mut done = UNBLOCKED.lock().unwrap_or_else(|p| p.into_inner());
        let want = armed & meaning::LISTENABLE;
        let missing = want & !*done;
        if missing == 0 {
            return;
        }
        let fd = CTL_PIPE_W.load(Ordering::Relaxed);
        if fd < 0 {
            return;
        }
        for bit in super::MEANINGS {
            if missing & bit != 0 {
                let byte = bit.trailing_zeros() as u8;
                // The write end is nonblocking; a full pipe (the drain
                // thread behind) is retried.
                loop {
                    // SAFETY: a one-byte write to the runtime's own pipe.
                    let n = unsafe { libc::write(fd, (&raw const byte).cast(), 1) };
                    if n == 1 {
                        break;
                    }
                    let e = std::io::Error::last_os_error().raw_os_error();
                    if e != Some(libc::EAGAIN) && e != Some(libc::EINTR) {
                        return;
                    }
                    drop(done);
                    std::thread::sleep(std::time::Duration::from_millis(1));
                    done = UNBLOCKED.lock().unwrap_or_else(|p| p.into_inner());
                }
            }
        }
        // Bounded: a drain thread gone at teardown must not hang
        // `listen`; the unblock is then simply not in force.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while *done & want != want {
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            if left.is_zero() {
                return;
            }
            done = UNBLOCKED_CV
                .wait_timeout(done, left)
                .unwrap_or_else(|p| p.into_inner())
                .0;
        }
    }

    /// Install the trampoline for the meaning's signal (`SA_RESTART`:
    /// pooled syscalls are not torn by a delivered signal; the
    /// reactor's `epoll_wait` handles EINTR regardless).
    pub fn listen_one(_h: &Hub, bit: i64) -> Result<(), ()> {
        let Some(sig) = to_signal(bit) else {
            return Err(());
        };
        // SAFETY: installing a static extern handler; the sigaction
        // struct is zeroed then filled, the mask emptied — the stack.rs
        // idiom.
        unsafe {
            let mut sa: libc::sigaction = std::mem::zeroed();
            sa.sa_sigaction = trampoline as extern "C" fn(libc::c_int) as usize;
            libc::sigemptyset(&mut sa.sa_mask);
            sa.sa_flags = libc::SA_RESTART;
            if libc::sigaction(sig, &sa, std::ptr::null_mut()) == 0 {
                Ok(())
            } else {
                Err(())
            }
        }
    }

    /// Set the meaning's signal to the host default or to ignored (wolf-lang#636,
    /// `[os.signal.disp]`) — `sigaction` with `SIG_DFL`/`SIG_IGN`, so a
    /// child inherits an ignore across `exec` exactly as POSIX says.
    pub fn set_disp(bit: i64, d: super::Disp) -> i64 {
        let Some(sig) = to_signal(bit) else {
            return sig_code::IO;
        };
        // SAFETY: a zeroed sigaction with a constant disposition.
        unsafe {
            let mut sa: libc::sigaction = std::mem::zeroed();
            sa.sa_sigaction = match d {
                super::Disp::Default => libc::SIG_DFL,
                super::Disp::Ignore => libc::SIG_IGN,
            };
            libc::sigemptyset(&mut sa.sa_mask);
            if libc::sigaction(sig, &sa, std::ptr::null_mut()) == 0 {
                sig_code::OK
            } else {
                sig_code::IO
            }
        }
    }

    /// wolf-lang#789 (wolf-lang#783, `[os.signal.disp.one]`): one meaning in the
    /// SENDING shape ([`host_signal`]: one bit of the table or `-N`, never
    /// 0) set ignored or back to the default. `KILL` and `STOP`, which no
    /// process can catch or ignore, are `INVALID` with the shape. A
    /// listenable meaning's signal — named by its bit or by its number —
    /// is the set call's ([`super::set_disposition`]: it ends a listen).
    /// `SEGMENT_FAULT` and `BUS_ERROR` are the stack guard's: the choice
    /// is recorded for a SENT one, and a real fault stays the runtime's
    /// (`task::stack`). Any other signal is `sigaction` with `SIG_IGN` or
    /// `SIG_DFL`, so a child inherits an ignore as POSIX says; the host's
    /// refusal is `IO`. wolf-lang#847 (wolf-lang#812, `[os.signal.host.reserved]`):
    /// the C library's own numbers ([`reserved`]: glibc's 32 and 33, whose
    /// `sigaction` refused them as `IO` until wolf-lang#847) are `INVALID`, by name,
    /// before the host is asked — the same on every C library.
    /// Codes are `os::proc_code`'s.
    pub fn set_disp_one(m: i64, d: super::Disp) -> i64 {
        use crate::os::proc_code;
        let sig = match host_signal(m, false) {
            Ok(sig) => sig,
            Err(c) => return c,
        };
        if sig == libc::SIGKILL || sig == libc::SIGSTOP || reserved(sig) {
            return proc_code::INVALID;
        }
        if let Some(&bit) = super::MEANINGS.iter().find(|&&b| to_signal(b) == Some(sig)) {
            return match super::set_disposition(bit, d) {
                sig_code::OK => proc_code::OK,
                _ => proc_code::IO,
            };
        }
        if crate::task::set_sent_fault(sig, matches!(d, super::Disp::Ignore)) {
            return proc_code::OK;
        }
        // SAFETY: a zeroed sigaction with a constant disposition.
        unsafe {
            let mut sa: libc::sigaction = std::mem::zeroed();
            sa.sa_sigaction = match d {
                super::Disp::Default => libc::SIG_DFL,
                super::Disp::Ignore => libc::SIG_IGN,
            };
            libc::sigemptyset(&mut sa.sa_mask);
            if libc::sigaction(sig, &sa, std::ptr::null_mut()) == 0 {
                proc_code::OK
            } else {
                proc_code::IO
            }
        }
    }

    /// wolf-lang#789 (wolf-lang#784, `[os.signal.exit]`): end THIS process by one
    /// meaning's signal (the sending shape), as a child's end by it reads
    /// to its parent: the signal set back to the default (the runtime's
    /// stack guard and any listen's trampoline let go of it), unblocked on
    /// the calling thread, and raised there — `raise(3)`, which does not
    /// return while the default ends the process. A process that lives on
    /// (the default of `CHILD`, `CONTINUE`, `URGENT` or `RESIZE` is to do
    /// nothing; a stop that is continued; a pid namespace's process 1,
    /// which the host does not end by a signal it has no handler for)
    /// exits with 128 + N. Only a shape refusal returns (`INVALID`).
    /// wolf-lang#847 (wolf-lang#812, `[os.signal.host.reserved]`): the C library's
    /// own numbers ([`reserved`]) are refused so, by name — until wolf-lang#847
    /// glibc's 32 and 33 never ended the process (its `sigaction` refuses
    /// the default and its `raise` does not deliver them: exit 160 and
    /// 161, measured on both tiers with and without a thread).
    pub fn exit_signal(m: i64) -> i64 {
        let sig = match host_signal(m, false) {
            Ok(sig) => sig,
            Err(c) => return c,
        };
        if reserved(sig) {
            return crate::os::proc_code::INVALID;
        }
        crate::prof::dump_on_exit();
        // wolf-lang#804 (`[os.term.restore]`): the restore before the raise — the
        // default ends the process with no runtime code after it.
        crate::term::restore_now();
        // SAFETY: a default disposition, an unblock and a raise of a
        // validated signal number on this thread.
        unsafe {
            let mut sa: libc::sigaction = std::mem::zeroed();
            sa.sa_sigaction = libc::SIG_DFL;
            libc::sigemptyset(&mut sa.sa_mask);
            libc::sigaction(sig, &sa, std::ptr::null_mut());
            let mut set: libc::sigset_t = std::mem::zeroed();
            libc::sigemptyset(&mut set);
            libc::sigaddset(&mut set, sig);
            libc::pthread_sigmask(libc::SIG_UNBLOCK, &set, std::ptr::null_mut());
            libc::raise(sig);
        }
        std::process::exit(128 + sig)
    }

    /// wolf-lang#1009 (wolf-lang#975, `[os.signal.action.one]`):
    /// ONE meaning's action, read and never changed — `sigaction` with a
    /// null new action, so no disposition and no mask moves. The meaning
    /// is the SENDING shape ([`host_signal`]: one bit of the table or `-N`,
    /// never 0); `KILL`, `STOP` and the C library's own numbers are asked
    /// of the host, whose refusal of the GET is `IO` with its number beside
    /// the row (Darwin: `EINVAL` on KILL and STOP; glibc: on 32 and 33).
    /// `Ok`: 0 the default, 1 ignored, 2 another handler — a listen's
    /// trampoline among them; the stack guard's reporter on `SIGSEGV` or
    /// `SIGBUS` answers the program's choice for a sent one (1 ignored,
    /// else 0), never 2. Codes are `os::proc_code`'s.
    pub fn action_one(m: i64) -> Result<i64, i64> {
        use crate::os::proc_code;
        crate::fs::os_error_clear();
        let sig = host_signal(m, false)?;
        // SAFETY: a read-only sigaction query into a zeroed struct.
        let h = unsafe {
            let mut old: libc::sigaction = std::mem::zeroed();
            if libc::sigaction(sig, std::ptr::null(), &mut old) != 0 {
                crate::fs::os_error_record(&std::io::Error::last_os_error());
                return Err(proc_code::IO);
            }
            old.sa_sigaction
        };
        Ok(if h == libc::SIG_DFL {
            0
        } else if h == libc::SIG_IGN {
            1
        } else if (sig == libc::SIGSEGV || sig == libc::SIGBUS) && crate::task::guard_holds(h) {
            i64::from(crate::task::sent_fault_ignored(sig))
        } else {
            2
        })
    }

    /// wolf-lang#715 (#681, `[os.signal.ignored]`): the listenable meanings whose
    /// signal is ignored now — `sigaction` with a null new action reads
    /// the disposition and changes nothing.
    pub fn ignored() -> i64 {
        let mut out = 0;
        for &m in &super::MEANINGS {
            let Some(sig) = to_signal(m) else { continue };
            // SAFETY: a read-only sigaction query into a zeroed struct.
            unsafe {
                let mut old: libc::sigaction = std::mem::zeroed();
                if libc::sigaction(sig, std::ptr::null(), &mut old) == 0
                    && old.sa_sigaction == libc::SIG_IGN
                {
                    out |= m;
                }
            }
        }
        out
    }

    /// Send one signal to THIS process. wolf-lang#715 (#691): to the calling
    /// THREAD (`raise(3)`), which POSIX says does not return until the
    /// handler has — so the trampoline has written its byte before
    /// `os_signal_raise` returns, and a poll after it sees the meaning.
    /// (`kill(getpid())`, used before, is process-directed: the host may
    /// hand it to another thread, which runs the trampoline after the
    /// call returns — the measured 2,000 of 2,000.) wolf-lang#1536: a thread
    /// that blocks the signal (an inherited mask, wolf-lang#489) unblocks this
    /// one for the raise and blocks it again after, so the signal acts
    /// before the call returns there too, listened for or not. One already
    /// waiting is delivered with it, first. `IO` for anything but one
    /// listenable meaning, or a failed send.
    pub fn raise(m: i64) -> i64 {
        if !super::one_listenable(m) {
            return sig_code::IO;
        }
        let Some(sig) = to_signal(m) else {
            return sig_code::IO;
        };
        // SAFETY: a zeroed set filled with one validated signal number, and
        // this thread's own mask. Nothing between the two changes of the
        // mask can unwind, and a signal that ends the process returns from
        // none of this.
        let rc = unsafe {
            let mut one: libc::sigset_t = std::mem::zeroed();
            let mut was: libc::sigset_t = std::mem::zeroed();
            libc::sigemptyset(&mut one);
            libc::sigaddset(&mut one, sig);
            if libc::pthread_sigmask(libc::SIG_UNBLOCK, &one, &mut was) != 0 {
                return sig_code::IO;
            }
            let rc = libc::raise(sig);
            if libc::sigismember(&was, sig) == 1 {
                libc::pthread_sigmask(libc::SIG_BLOCK, &one, std::ptr::null_mut());
            }
            rc
        };
        if rc == 0 { sig_code::OK } else { sig_code::IO }
    }

    /// wolf-lang#768 (#740, `[os.signal.host]`): the host's last signal number.
    /// linux: the C library's `SIGRTMAX` (64 under glibc and musl,
    /// measured by wolf-lang#759); macOS: 31 (`NSIG` 32, measured by wolf-lang#759); any
    /// other host is not measured, so it answers `unsupported` rather
    /// than guess.
    pub fn last() -> Option<libc::c_int> {
        #[cfg(any(target_os = "linux", target_os = "android"))]
        {
            Some(libc::SIGRTMAX())
        }
        #[cfg(target_os = "macos")]
        {
            Some(31)
        }
        #[cfg(not(any(target_os = "linux", target_os = "android", target_os = "macos")))]
        {
            None
        }
    }

    /// wolf-lang#768 (`[os.signal.host]`): the C library's real-time range, or
    /// (0, 0) on a host with none (macOS). `None` where [`last`] is.
    pub fn realtime() -> Option<(libc::c_int, libc::c_int)> {
        #[cfg(any(target_os = "linux", target_os = "android"))]
        {
            Some((libc::SIGRTMIN(), libc::SIGRTMAX()))
        }
        #[cfg(target_os = "macos")]
        {
            Some((0, 0))
        }
        #[cfg(not(any(target_os = "linux", target_os = "android", target_os = "macos")))]
        {
            None
        }
    }

    /// wolf-lang#768 (#740, `[os.signal.send]`, `[os.signal.host]`): the host
    /// signal a SENDING call's (or `os_signal_text`'s) meaning names —
    /// 0 for the meaning 0 when `zero` allows it, one bit of the table
    /// for its signal, or `-N` for the host's signal `N`, `1 <= N <=`
    /// [`last`]. Anything else is `INVALID`.
    /// wolf-lang#847 (wolf-lang#812, `[os.signal.host.reserved]`): whether host
    /// signal `sig` is the C library's own — on linux the kernel's
    /// real-time signals from its first, 32, up to the C library's first
    /// (`SIGRTMIN()`, which signal(7) says the library moves past the ones
    /// it keeps): glibc's 32 and 33 (nptl(7): its threads' cancellation
    /// and set-id signals; glibc installs its own handler on 33 when a
    /// process starts its second thread, measured), musl's 32 to 34. A
    /// program may send them and read their words; it may not set them or
    /// end itself by one. macOS has no real-time signals: none.
    pub fn reserved(sig: libc::c_int) -> bool {
        #[cfg(any(target_os = "linux", target_os = "android"))]
        {
            (32..libc::SIGRTMIN()).contains(&sig)
        }
        #[cfg(not(any(target_os = "linux", target_os = "android")))]
        {
            let _ = sig;
            false
        }
    }

    pub fn host_signal(m: i64, zero: bool) -> Result<libc::c_int, i64> {
        use crate::os::proc_code;
        if m == 0 {
            return if zero { Ok(0) } else { Err(proc_code::INVALID) };
        }
        if m < 0 {
            let Some(last) = last() else {
                return Err(proc_code::INVALID);
            };
            return match m.checked_neg().map(libc::c_int::try_from) {
                Some(Ok(n)) if (1..=last).contains(&n) => Ok(n),
                _ => Err(proc_code::INVALID),
            };
        }
        if !super::one_sendable(m) {
            return Err(proc_code::INVALID);
        }
        to_signal(m).ok_or(proc_code::INVALID)
    }

    /// `kill(target, sig)` and the host's answer as an `os::proc_code`
    /// (wolf-lang#715's map: `ESRCH` not_found, `EPERM` denied, `EINVAL` invalid,
    /// anything else io). The caller has checked the shape.
    fn kill_code(target: libc::pid_t, sig: libc::c_int) -> i64 {
        use crate::os::proc_code;
        // SAFETY: kill with a target and a signal the caller validated.
        if unsafe { libc::kill(target, sig) } == 0 {
            return proc_code::OK;
        }
        match std::io::Error::last_os_error().raw_os_error() {
            Some(libc::ESRCH) => proc_code::NOT_FOUND,
            Some(libc::EPERM) => proc_code::DENIED,
            Some(libc::EINVAL) => proc_code::INVALID,
            _ => proc_code::IO,
        }
    }

    /// wolf-lang#715 (#141, `[os.signal.send]`): `kill(pid, sig)` for a pid > 0
    /// and one meaning (wolf-lang#768: or `-N`, a host number), or signal 0 for
    /// `m == 0` (the existence and permission check). Codes are
    /// `os::proc_code`'s.
    pub fn send(pid: i64, m: i64) -> i64 {
        use crate::os::proc_code;
        let Ok(p) = libc::pid_t::try_from(pid) else {
            return proc_code::INVALID;
        };
        if p <= 0 {
            return proc_code::INVALID;
        }
        match host_signal(m, true) {
            // wolf-lang#789 (macOS): a fault signal to this process is announced
            // first, so the stack guard can tell it from a fault.
            // SAFETY: getpid has no preconditions.
            Ok(sig) if p == unsafe { libc::getpid() } => self_kill(p, sig),
            Ok(sig) => kill_code(p, sig),
            Err(c) => c,
        }
    }

    /// wolf-lang#789: `kill_code` of a target that includes this process, the
    /// fault signals announced to the stack guard first
    /// (`task::note_self_send`) and the note taken back on a refusal.
    fn self_kill(target: libc::pid_t, sig: libc::c_int) -> i64 {
        let fault = sig == libc::SIGSEGV || sig == libc::SIGBUS;
        if fault {
            crate::task::note_self_send(sig, true);
        }
        let rc = kill_code(target, sig);
        if fault && rc != crate::os::proc_code::OK {
            crate::task::note_self_send(sig, false);
        }
        rc
    }

    /// wolf-lang#768 (#739, `[os.signal.send.group]`): `kill(-pgid, sig)` — every
    /// member of group `pgid` this process may signal. A `pgid` of 1 or
    /// less is `INVALID` before the host: `kill`'s `-1` is every process
    /// (`[os.signal.send.all]`), not group 1, and 0 is the caller's own
    /// group, which a program names by `os_pgid()`.
    pub fn send_group(pgid: i64, m: i64) -> i64 {
        use crate::os::proc_code;
        let Ok(g) = libc::pid_t::try_from(pgid) else {
            return proc_code::INVALID;
        };
        if g <= 1 {
            return proc_code::INVALID;
        }
        match host_signal(m, true) {
            // wolf-lang#789 (macOS): a send to this process's own group reaches it.
            // SAFETY: getpgrp has no preconditions.
            Ok(sig) if g == unsafe { libc::getpgrp() } => self_kill(-g, sig),
            Ok(sig) => kill_code(-g, sig),
            Err(c) => c,
        }
    }

    /// wolf-lang#768 (#739, `[os.signal.send.all]`): `kill(-1, sig)` — every
    /// process this one may signal, itself excepted (the host decides
    /// which; linux also leaves out its namespace's pid 1).
    pub fn send_all(m: i64) -> i64 {
        match host_signal(m, true) {
            Ok(sig) => kill_code(-1, sig),
            Err(c) => c,
        }
    }

    /// wolf-lang#768 (#741, `[os.signal.text]`): the C library's description of
    /// one signal, read in the C locale. `strsignal(3)` translates by the
    /// calling thread's locale (wolf never calls `setlocale`, so the
    /// global one is "C" already); the read sets the C locale on this
    /// thread around the call anyway (`uselocale(3)`), so the words do
    /// not depend on what an embedding process chose. The C library may
    /// answer from a buffer it reuses, so the read is serialized and
    /// copied out under one lock. wolf-lang#789 (wolf-lang#787): the meaning 0 is
    /// signal 0, and its words are `strsignal(0)`'s — glibc's `Unknown
    /// signal 0`, the row GNU `kill -t` and `kill -L` print for `EXIT`.
    pub fn text(m: i64) -> Result<String, i64> {
        static READ: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let sig = host_signal(m, true)?;
        let _one = READ
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // SAFETY: a locale made from the name "C" (or none), installed
        // on this thread only for the read and put back; the text is
        // copied out before the lock is let go.
        // newlocale(3): with a null base, every category absent from
        // the mask uses POSIX (equivalent to C). A zero mask therefore
        // makes the whole C locale without libc-specific mask bindings.
        unsafe {
            let c_locale = libc::newlocale(0, c"C".as_ptr(), std::ptr::null_mut());
            let before = if c_locale.is_null() {
                std::ptr::null_mut()
            } else {
                libc::uselocale(c_locale)
            };
            let p = libc::strsignal(sig);
            let out = if p.is_null() {
                None
            } else {
                Some(std::ffi::CStr::from_ptr(p).to_string_lossy().into_owned())
            };
            if !c_locale.is_null() {
                libc::uselocale(before);
                libc::freelocale(c_locale);
            }
            // POSIX says `strsignal` always answers a string; a C library
            // that answered none reads as the empty text, never a row the
            // call does not declare.
            Ok(out.unwrap_or_default())
        }
    }

    /// wolf-lang#715 (`[os.signal.number]`): the host's number for one meaning,
    /// or `-INVALID`.
    pub fn number(m: i64) -> i64 {
        if !super::one_sendable(m) {
            return -crate::os::proc_code::INVALID;
        }
        to_signal(m).map_or(-crate::os::proc_code::INVALID, i64::from)
    }

    /// wolf-lang#1011 (wolf-lang#1006): the unit tests' stand-ins for the drain
    /// thread's races, compiled into no runtime a program links. The park
    /// for a fork's hold may leave an errno (the futex's EAGAIN when
    /// `fork_release`'s unpark lands between std's parker state change and
    /// its `FUTEX_WAIT`, pelt#103's strace), and the drain thread's next poll
    /// may answer a chosen errno (EINTR, a transient failure, a fatal one).
    #[cfg(test)]
    pub(super) mod hook {
        use super::{
            POLL_SHORT, READER_GONE, READER_HELD, READER_LOOPING, READER_STATE, errno_slot,
        };
        use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU8, AtomicUsize, Ordering};

        pub const GONE: u8 = READER_GONE;
        pub const HELD: u8 = READER_HELD;
        pub const LOOPING: u8 = READER_LOOPING;
        /// The poll failure this host's poll(2) names a moment's shortage.
        pub const SHORT: libc::c_int = POLL_SHORT;
        /// The errno every park for a fork's hold leaves (0: none).
        pub static PARK_ERRNO: AtomicI32 = AtomicI32::new(0);
        /// The errno the drain thread's next poll answers, -1 (0: its own
        /// answer); taken once.
        pub static POLL_ERRNO: AtomicI32 = AtomicI32::new(0);
        /// Parks for a fork's hold so far.
        pub static PARKS: AtomicUsize = AtomicUsize::new(0);
        /// Drain threads started so far (a `pthread_t` is no name for one:
        /// macOS hands a gone thread's to the next).
        pub static STARTS: AtomicUsize = AtomicUsize::new(0);
        /// The running drain thread's `pthread_t` (0: none yet).
        pub static READER_PTHREAD: AtomicUsize = AtomicUsize::new(0);

        pub(in super::super) fn after_park() {
            let e = PARK_ERRNO.load(Ordering::SeqCst);
            if e != 0 {
                // SAFETY: this thread's own errno.
                unsafe { *errno_slot() = e };
            }
        }

        /// The poll's answer `n`, or -1 with the planted errno.
        pub(in super::super) fn poll_answer(n: libc::c_int) -> libc::c_int {
            let e = POLL_ERRNO.swap(0, Ordering::SeqCst);
            if e == 0 {
                return n;
            }
            // SAFETY: this thread's own errno.
            unsafe { *errno_slot() = e };
            -1
        }

        pub fn reader_state() -> u8 {
            READER_STATE.load(Ordering::SeqCst)
        }

        /// `sig` aimed at the drain thread itself (the thread a SIGCHLD
        /// lands on while a fork blocks every catchable signal on main).
        pub fn signal_reader(sig: libc::c_int) {
            let t = READER_PTHREAD.load(Ordering::SeqCst);
            assert_ne!(t, 0, "a drain thread to signal");
            // SAFETY: a live thread of this process (the drain thread
            // records itself before its loop), a valid signal number.
            let rc = unsafe { libc::pthread_kill(t as libc::pthread_t, sig) };
            assert_eq!(rc, 0, "pthread_kill on the drain thread");
        }

        /// wolf-lang#1053 (wolf-lang#1022): armed, the drain thread's next claim that
        /// fails (a fork holds it as it comes back from its poll) stops
        /// right there, says so, and waits for the row's go: the gap in
        /// which a fork's release can land. Taken once.
        pub static GAP_ARMED: AtomicBool = AtomicBool::new(false);
        pub static IN_GAP: AtomicBool = AtomicBool::new(false);
        pub static GAP_GO: AtomicBool = AtomicBool::new(false);
        /// wolf-lang#1053: armed, the drain thread stops on its way to work (back from
        /// its poll, past the fork's hold), records the state the fork reads
        /// there, says so, and waits for the row's go. Taken once.
        pub static WORK_ARMED: AtomicBool = AtomicBool::new(false);
        pub static AT_WORK: AtomicBool = AtomicBool::new(false);
        pub static WORK_GO: AtomicBool = AtomicBool::new(false);
        pub static WORK_STATE: AtomicU8 = AtomicU8::new(0);

        fn until(go: &AtomicBool) {
            while !go.load(Ordering::SeqCst) {
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
        }

        pub(in super::super) fn after_failed_claim() {
            if GAP_ARMED.swap(false, Ordering::SeqCst) {
                IN_GAP.store(true, Ordering::SeqCst);
                until(&GAP_GO);
            }
        }

        pub(in super::super) fn at_work() {
            if WORK_ARMED.swap(false, Ordering::SeqCst) {
                WORK_STATE.store(READER_STATE.load(Ordering::SeqCst), Ordering::SeqCst);
                AT_WORK.store(true, Ordering::SeqCst);
                until(&WORK_GO);
            }
        }
    }
}

#[cfg(windows)]
mod sys {
    use super::{HUB, Hub, deliver, meaning, sig_code};
    use std::sync::Once;

    /// `SetConsoleCtrlHandler` event codes.
    const CTRL_C_EVENT: u32 = 0;
    const CTRL_BREAK_EVENT: u32 = 1;
    const CTRL_CLOSE_EVENT: u32 = 2;
    /// What the console's default handler exits an unhandled Ctrl+C
    /// with — the disposition an unlistened TERMINATE/QUIT self-raise
    /// mirrors.
    const STATUS_CONTROL_C_EXIT: u32 = 0xC000_013A;

    // Declared directly (no `windows-sys` in the runtime); both
    // are kernel32, on every wolf link line.
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn SetConsoleCtrlHandler(handler: unsafe extern "system" fn(u32) -> i32, add: i32) -> i32;
        fn ExitProcess(code: u32) -> !;
    }

    static HANDLER: Once = Once::new();

    /// Nothing to start: the console handler is installed by the
    /// first `listen`, and the system runs it on a thread of its own.
    pub fn init(_h: &'static Hub) -> std::io::Result<()> {
        Ok(())
    }

    /// Nothing runs that could be missing.
    pub fn running() -> bool {
        true
    }

    /// No signal masks on windows: console control events are not
    /// blocked by one (wolf-lang#483 is a unix fact).
    pub fn unblock(_armed: i64) {}

    /// The spec'd table (`[os.signal.platform]`): CTRL_C → TERMINATE,
    /// CTRL_BREAK → QUIT, CTRL_CLOSE → TERMINATE. Everything else
    /// (logoff, shutdown) is not ours: 0.
    fn from_event(ev: u32) -> i64 {
        match ev {
            CTRL_C_EVENT | CTRL_CLOSE_EVENT => meaning::TERMINATE,
            CTRL_BREAK_EVENT => meaning::QUIT,
            _ => 0,
        }
    }

    /// The console handler — the trampoline's twin, run by the system
    /// on its own thread in normal context: lock the hub, enqueue,
    /// wake. TRUE (handled) when the program listens for the meaning;
    /// FALSE otherwise, so the console's default disposition (process
    /// exit) applies exactly as an unhandled SIGTERM's would.
    unsafe extern "system" fn ctrl_handler(ev: u32) -> i32 {
        let m = from_event(ev);
        if m == 0 {
            return 0;
        }
        let Some(h) = HUB.get() else {
            return 0;
        };
        let listened = h.state.lock().unwrap_or_else(|p| p.into_inner()).installed & m != 0;
        if !listened {
            return 0;
        }
        deliver(h, m);
        1
    }

    /// Install the one console handler (once, on the first listened
    /// meaning of any kind — RELOAD/UPGRADE included, which only
    /// self-delivery can ever reach here). A failed install is `IO`.
    pub fn listen_one(_h: &Hub, bit: i64) -> Result<(), ()> {
        // wolf-lang#636: the terminal and child meanings have no console event
        // behind them — a listen for one is `io`, by name in the clause
        // (`[os.signal.platform]`).
        if bit & !meaning::V1 != 0 {
            return Err(());
        }
        let mut ok = true;
        HANDLER.call_once(|| {
            // SAFETY: registering a static extern fn with the console.
            ok = unsafe { SetConsoleCtrlHandler(ctrl_handler, 1) } != 0;
        });
        if ok { Ok(()) } else { Err(()) }
    }

    /// Self-delivery, in process (the module doc says why there is no
    /// console twin of `kill(getpid())`): a listened meaning is
    /// enqueued as the console handler would enqueue it; an unlistened
    /// TERMINATE/QUIT ends the process as an unhandled Ctrl+C does; an
    /// unlistened RELOAD/UPGRADE has no disposition to reach and is
    /// dropped. An unmapped meaning is `IO`.
    pub fn raise(m: i64) -> i64 {
        if !matches!(
            m,
            meaning::RELOAD | meaning::TERMINATE | meaning::QUIT | meaning::UPGRADE
        ) {
            return sig_code::IO;
        }
        let Ok(h) = super::try_hub() else {
            return sig_code::IO;
        };
        let listened = h.state.lock().unwrap_or_else(|p| p.into_inner()).installed & m != 0;
        if listened {
            deliver(h, m);
        } else if m == meaning::TERMINATE || m == meaning::QUIT {
            // SAFETY: process exit with the console's own status.
            unsafe { ExitProcess(STATUS_CONTROL_C_EXIT) };
        }
        sig_code::OK
    }

    /// wolf-lang#636: no `SIG_IGN`/`SIG_DFL` on windows — every disposition call
    /// is `unsupported`, by name (`[os.signal.disp]`).
    pub fn set_disp(_bit: i64, _d: super::Disp) -> i64 {
        sig_code::UNSUPPORTED
    }

    /// wolf-lang#715: nothing to settle — the console handler enqueues under the
    /// hub lock itself, so a delivery is on the queue when it returns.
    pub fn settle(_installed: i64) {}

    /// wolf-lang#715: no self-pipe on windows.
    pub fn drain(_h: &Hub, _st: &mut super::HubState) -> bool {
        false
    }

    /// wolf-lang#725 (`[os.signal.wait.fd]`): no descriptor wait beside the
    /// console — by name, after the shape.
    pub fn wait_fd(_h_fd: i64, _want: i64) -> i64 {
        -sig_code::UNSUPPORTED
    }

    /// wolf-lang#804 (`[os.signal.wait.fds]`): no descriptor wait beside the
    /// console — by name, after the shape.
    pub fn wait_fds(_handles: &[i64], _want: i64, _deadline_ms: i64) -> Result<(i64, i64), i64> {
        Err(sig_code::UNSUPPORTED)
    }

    /// wolf-lang#715 (`[os.signal.ignored]`): no dispositions to read — by name.
    pub fn ignored() -> i64 {
        -sig_code::UNSUPPORTED
    }

    /// wolf-lang#715 (`[os.signal.number]`): no signal numbers on windows.
    pub fn number(m: i64) -> i64 {
        use crate::os::proc_code;
        if !super::one_sendable(m) {
            return -proc_code::INVALID;
        }
        -proc_code::UNSUPPORTED
    }

    /// wolf-lang#768 (`[os.signal.host]`): windows has no signal numbers.
    pub fn last() -> Option<i32> {
        None
    }

    /// wolf-lang#768 (`[os.signal.host]`): no real-time range either.
    pub fn realtime() -> Option<(i32, i32)> {
        None
    }

    /// wolf-lang#768 (`[os.signal.send]`, `[os.signal.host]`): the SHAPE of a
    /// sending call's meaning on a host with no signal numbers — 0 (when
    /// `zero` allows it), one bit of the table, or any `-N` (windows has
    /// no last number to hold `N` to: a host number is past the shape
    /// and the call is `unsupported` with the rest). `Ok` carries no
    /// signal: nothing is sent here.
    pub fn host_signal(m: i64, zero: bool) -> Result<i32, i64> {
        use crate::os::proc_code;
        if (m == 0 && zero) || m < 0 || super::one_sendable(m) {
            Ok(0)
        } else {
            Err(proc_code::INVALID)
        }
    }

    /// wolf-lang#715 (`[os.signal.send]`): the console has no signal to send to
    /// another process — `unsupported` by name, after the shape.
    pub fn send(pid: i64, m: i64) -> i64 {
        use crate::os::proc_code;
        if pid <= 0 || pid > i64::from(i32::MAX) {
            return proc_code::INVALID;
        }
        match host_signal(m, true) {
            Ok(_) => proc_code::UNSUPPORTED,
            Err(c) => c,
        }
    }

    /// wolf-lang#768 (`[os.signal.send.group]`): no process groups for signals
    /// on windows — `unsupported` by name, after the shape.
    pub fn send_group(pgid: i64, m: i64) -> i64 {
        use crate::os::proc_code;
        if pgid <= 1 || pgid > i64::from(i32::MAX) {
            return proc_code::INVALID;
        }
        match host_signal(m, true) {
            Ok(_) => proc_code::UNSUPPORTED,
            Err(c) => c,
        }
    }

    /// wolf-lang#768 (`[os.signal.send.all]`): `unsupported` after the shape.
    pub fn send_all(m: i64) -> i64 {
        use crate::os::proc_code;
        match host_signal(m, true) {
            Ok(_) => proc_code::UNSUPPORTED,
            Err(c) => c,
        }
    }

    /// wolf-lang#768 (`[os.signal.text]`): no signal descriptions on windows —
    /// `unsupported` after the shape (wolf-lang#789: 0 is in the shape).
    pub fn text(m: i64) -> Result<String, i64> {
        host_signal(m, true)?;
        Err(crate::os::proc_code::UNSUPPORTED)
    }

    /// wolf-lang#789 (`[os.signal.disp.one]`): no dispositions on windows —
    /// `unsupported` after the shape (0, `KILL` and `STOP` are `invalid`).
    pub fn set_disp_one(m: i64, _d: super::Disp) -> i64 {
        use crate::os::proc_code;
        if m == 0 || m == meaning::KILL || m == meaning::STOP {
            return proc_code::INVALID;
        }
        match host_signal(m, false) {
            Ok(_) => proc_code::UNSUPPORTED,
            Err(c) => c,
        }
    }

    /// wolf-lang#789 (`[os.signal.exit]`): no signal to end by on windows —
    /// `unsupported` after the shape.
    pub fn exit_signal(m: i64) -> i64 {
        match host_signal(m, false) {
            Ok(_) => crate::os::proc_code::UNSUPPORTED,
            Err(c) => c,
        }
    }

    /// wolf-lang#1009 (`[os.signal.action.one]`): no dispositions to read on windows
    /// — `unsupported` after the shape (0 is `invalid`).
    pub fn action_one(m: i64) -> Result<i64, i64> {
        crate::fs::os_error_clear();
        host_signal(m, false)?;
        Err(crate::os::proc_code::UNSUPPORTED)
    }
}

/// `os_signal_listen(set)` — register interest in a set of meanings,
/// installing the platform's delivery for each ([`sys::listen_one`]).
/// Idempotent per meaning. `IO` for a set that is empty or holds a bit
/// that is not a listenable meaning (wolf-lang#715, #679: before, such a bit was
/// dropped and the call answered ok), before anything changes; `IO` if
/// any install fails, or if the host will not give the hub (wolf-lang#772,
/// #763: a program the entry shim started has it already).
pub fn listen(mask: i64) -> i64 {
    if !listenable_set(mask) {
        return sig_code::IO;
    }
    // wolf-lang#772 (#763): a hub the host will not give is `io`, never an abort.
    let Ok(h) = try_hub() else {
        return sig_code::IO;
    };
    let mut st = h.state.lock().unwrap_or_else(|p| p.into_inner());
    for &bit in &MEANINGS {
        if mask & bit != 0 && st.installed & bit == 0 {
            if sys::listen_one(h, bit).is_err() {
                return sig_code::IO;
            }
            st.installed |= bit;
        }
    }
    let armed = st.installed & mask;
    // The unblock waits on the drain thread, which takes the hub lock to
    // deliver: release it first.
    drop(st);
    sys::unblock(armed);
    sig_code::OK
}

// ---- the fork (wolf-lang#803, `[os.proc.fork]`) ------------------------

/// wolf-lang#803: hold the hub's drain thread for a fork (nothing where the hub was
/// never made).
#[cfg(unix)]
pub(crate) fn fork_hold() {
    sys::fork_hold();
}

/// wolf-lang#803: the parent's side after the fork.
#[cfg(unix)]
pub(crate) fn fork_release() {
    sys::fork_release();
}

/// wolf-lang#803: the child's hub — its own pipes in place of the inherited ones,
/// with signals still blocked; its drain thread comes at its first wait
/// or listen. `Ok(false)`: no hub was made, nothing inherited.
#[cfg(unix)]
pub(crate) fn fork_child_pipes() -> std::io::Result<bool> {
    match HUB.get() {
        Some(h) => sys::fork_child_pipes(h).map(|()| true),
        None => Ok(false),
    }
}

/// The oldest queued meaning in `want`, taken off the queue.
fn take(st: &mut HubState, want: i64) -> Option<i64> {
    let pos = st.queue.iter().position(|&m| m & want != 0)?;
    st.queue.remove(pos)
}

/// wolf-lang#715 (#691): the meanings installed now, read under the lock.
fn installed(h: &Hub) -> i64 {
    h.state.lock().unwrap_or_else(|p| p.into_inner()).installed
}

/// Run `open`, a host open, so that no listened signal can make it miss
/// its partner; `is_fifo` says whether it may park for one.
///
/// macOS answers `EINTR` to an open its partner has already woken when a
/// handled signal is pending too, `SA_RESTART` or not, and by then the
/// partner may have written and gone: an open asked again waits for ever,
/// and the bytes are lost. So a FIFO is opened on a thread of its own that
/// takes no signal, while this one waits for it. A signal then goes where
/// it always went, this thread first, and is heard while the open is
/// parked. Blocking the signals here instead hands them to the drain
/// thread, and one sent while the process was stopped was then not heard
/// for as long as anyone looked (3 s, macOS 26.4) after it went on.
///
/// A program that listens for nothing pays one load, one that listens a
/// `stat` for each open. A host that refuses the thread gets the plain
/// open. Linux answers such an open with its descriptor, so this is
/// `open()` there.
pub(crate) fn whole_open<R: Send>(
    is_fifo: impl FnOnce() -> bool,
    open: impl Fn() -> R + Sync,
) -> R {
    #[cfg(target_os = "macos")]
    if HUB.get().is_some_and(|h| installed(h) != 0) && is_fifo() {
        let there = std::thread::scope(|s| {
            std::thread::Builder::new()
                .name("wolf-open".into())
                .stack_size(128 << 10)
                .spawn_scoped(s, || {
                    sys::block_all();
                    #[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
                    crate::helper_rows::plant("wolf-open");
                    open()
                })
                .ok()
                .and_then(|t| t.join().ok())
        });
        if let Some(r) = there {
            return r;
        }
    }
    #[cfg(not(target_os = "macos"))]
    let _ = is_fifo;
    open()
}

/// `os_signal_wait(set)` — park the calling task until a meaning in
/// `set` is delivered, returning that meaning. Parks through
/// `task::blocking` (pool compensation, c19). A KILL teardown point
/// (`[conc.proc.kill]`): a killed supervisor terminates at the wait
/// instead of hanging on a signal that never comes. Plain cancellation
/// keeps waiting (the net tier's kill-only posture — the `{io}` row
/// vocabulary has no cancellation row). A set [`listen`] would refuse
/// is `-IO` (nothing could ever arrive — never a hang), and so is a hub
/// the host will not give (wolf-lang#772, #763). Its first look
/// is a poll's (wolf-lang#715, #691): a signal delivered or pending before the
/// call is taken without parking.
pub fn wait(mask: i64) -> i64 {
    if !listenable_set(mask) {
        return -sig_code::IO;
    }
    let want = mask;
    // wolf-lang#772 (#763): a hub the host will not give is `io`, never an abort.
    let Ok(h) = try_hub() else {
        return -sig_code::IO;
    };
    sys::settle(installed(h));
    blocking(|| {
        let scope = current_scope();
        let mut remade = false;
        let mut st = h.state.lock().unwrap_or_else(|p| p.into_inner());
        loop {
            sys::drain(h, &mut st);
            if let Some(m) = take(&mut st, want) {
                return m;
            }
            if let Some(s) = scope.as_ref()
                && s.is_killed()
            {
                drop(st);
                // Kill teardown terminates the task here; on a killed
                // proc's unwindable frame it never returns, so the
                // `-IO` below is only the C/main-frame fallback.
                kill_teardown_check(s);
                return -sig_code::IO;
            }
            // wolf-lang#1011 (wolf-lang#1006): the drain thread is the one waker of
            // this park, so a wait never parks without it. One that ended
            // (read here, under the lock its end clears READER_UP under) is
            // made again, once a call: gone again, the wait is `io`, as a
            // hub the host will not give is — never a park for ever.
            if !sys::running() {
                drop(st);
                if remade || try_hub().is_err() {
                    return -sig_code::IO;
                }
                remade = true;
                st = h.state.lock().unwrap_or_else(|p| p.into_inner());
                continue;
            }
            // wolf-lang#771 (wolf-lang#680, `[os.signal.wait]`): with no scope
            // that can be killed the wait has no timer — an idle wait
            // wakes for nothing (it was a 5 ms tick: about 195 context
            // switches a second, measured at 0.2.30). Whoever moves a
            // meaning onto the queue wakes it ([`sys::drain`] on unix,
            // [`deliver`] on windows). Inside a scope that can be killed
            // it still looks for a kill every 5 ms.
            st = match scope {
                Some(_) => {
                    h.cv.wait_timeout(st, Duration::from_millis(5))
                        .unwrap_or_else(|p| p.into_inner())
                        .0
                }
                None => h.cv.wait(st).unwrap_or_else(|p| p.into_inner()),
            };
        }
    })
}

/// `os_signal_ignore(set)` / `os_signal_default(set)` (wolf-lang#636,
/// `[os.signal.disp]`): every meaning in `set` stops being listened and
/// its signal is ignored, or does what the host does by default. A set
/// [`listen`] would refuse is `IO` before anything changes; windows is
/// `UNSUPPORTED`. Meanings already queued stay queued for a `wait` or
/// `poll` — they arrived while listened.
pub fn set_disposition(mask: i64, d: Disp) -> i64 {
    if !listenable_set(mask) {
        return sig_code::IO;
    }
    for &bit in &MEANINGS {
        if mask & bit == 0 {
            continue;
        }
        let rc = sys::set_disp(bit, d);
        if rc != sig_code::OK {
            return rc;
        }
        if let Some(h) = HUB.get() {
            h.state.lock().unwrap_or_else(|p| p.into_inner()).installed &= !bit;
        }
    }
    sig_code::OK
}

/// `os_signal_poll(set)` (wolf-lang#636, `[os.signal.poll]`): the oldest queued
/// meaning in `set`, taken off the queue, or 0 when none has arrived —
/// never a wait. A program that never listened has nothing queued (and
/// no hub is built for the question). A set [`listen`] would refuse is
/// `-IO`. **Exact since wolf-lang#715 (#691):** it first lets every pending
/// signal of a listened meaning be delivered on this thread and waits
/// out a trampoline mid-write ([`sys::settle`]), then reads the
/// self-pipe itself under the hub lock ([`sys::drain`]) — so a signal
/// whose trampoline has run, or that is pending for this process, is on
/// the queue before the poll looks.
pub fn poll(mask: i64) -> i64 {
    if !listenable_set(mask) {
        return -sig_code::IO;
    }
    let Some(h) = HUB.get() else {
        return 0;
    };
    sys::settle(installed(h));
    let mut st = h.state.lock().unwrap_or_else(|p| p.into_inner());
    sys::drain(h, &mut st);
    take(&mut st, mask).unwrap_or(0)
}

/// `os_signal_wait_fd(fd, set)` (wolf-lang#725, wolf-lang#719,
/// `[os.signal.wait.fd]`): park until a meaning in `set` is delivered —
/// answered and taken off the queue, as [`wait`] does — or the file `fd`
/// names has something to read (0; nothing is read). A set [`listen`]
/// would refuse is `-IO` (shape first), then windows `-UNSUPPORTED`,
/// then a closed or forged handle `-IO`. The exactness of [`poll`] holds
/// for its looks.
pub fn wait_fd(fd: i64, mask: i64) -> i64 {
    if !listenable_set(mask) {
        return -sig_code::IO;
    }
    sys::wait_fd(fd, mask)
}

/// wolf-lang#848 (wolf-lang#818, `[os.signal.wait.write]`): bit 62 of an element of
/// `os_signal_wait_fds`'s list asks whether the handle in the other bits
/// TAKES A WRITE (`POLLOUT`) instead of whether it has something to read.
/// A negative element keeps its sign (no handle: `io`, as before).
pub const WAIT_WRITE: i64 = 1 << 62;

/// An element of the wait's list as (the handle, a write interest).
pub fn split_write_interest(h: i64) -> (i64, bool) {
    if h >= 0 && h & WAIT_WRITE != 0 {
        (h & !WAIT_WRITE, true)
    } else {
        (h, false)
    }
}

/// `os_signal_wait_fds(fds, set, deadline_ms)` (wolf-lang#804, wolf-lang#795,
/// `[os.signal.wait.fds]`): park until a meaning in `set`
/// is delivered — `(-1, m)`, taken off the queue as [`wait`] takes it —
/// or one of the files `fds` names has something to read — `(i, 0)`, the
/// lowest such index, nothing read — or `deadline_ms` passes — `(-1, 0)`.
/// The meaning wins when both are ready. 0 looks once, -1 waits for ever.
/// The order of refusal: a set [`listen`] would refuse is `IO` (shape
/// first, as [`wait_fd`]); a deadline below -1 `INVALID`; then windows
/// `UNSUPPORTED`, by name; then a closed or forged handle, or a hub or
/// pipe the host will not give, `IO`. Codes are `os::proc_code`'s.
/// [`wait_fd`] is its one-descriptor case with no deadline.
pub fn wait_fds(fds: &[i64], mask: i64, deadline_ms: i64) -> Result<(i64, i64), i64> {
    use crate::os::proc_code;
    if !listenable_set(mask) {
        return Err(proc_code::IO);
    }
    if deadline_ms < -1 {
        return Err(proc_code::INVALID);
    }
    sys::wait_fds(fds, mask, deadline_ms).map_err(|c| {
        if c == sig_code::UNSUPPORTED {
            proc_code::UNSUPPORTED
        } else {
            proc_code::IO
        }
    })
}

/// wolf-lang#1102 (`[os.ready.wait]`, `[os.ready.set]`): the meaning half of the one
/// wait around the caller's look ([`sys::wait_looking`]); `want` 0 asks for
/// no meaning. Unix: the hub's wake pipe.
#[cfg(unix)]
pub fn wait_looking<T>(
    want: i64,
    deadline_ms: i64,
    look: impl FnMut(Option<std::os::fd::RawFd>, i32) -> Result<Option<T>, i32>,
) -> Result<(Option<T>, i64), i32> {
    sys::wait_looking(want, deadline_ms, look)
}

/// wolf-lang#715 (#681, `[os.signal.ignored]`): the listenable meanings whose
/// signal is ignored now, or `-UNSUPPORTED` (windows). Read before the
/// program's first `ignore`, `default` or `listen` of a meaning, it is
/// the disposition the process started with.
pub fn ignored() -> i64 {
    sys::ignored()
}

/// wolf-lang#715 (#141, `[os.signal.send]`): one meaning to process `pid`, or
/// with `m == 0` the check that one could be sent. `os::proc_code`'s
/// codes (0 ok, 1 not_found, 2 denied, 5 unsupported, 6 invalid, 4 io).
pub fn send(pid: i64, m: i64) -> i64 {
    sys::send(pid, m)
}

/// wolf-lang#715 (`[os.signal.number]`): the host's number for one meaning, or
/// a negated `os::proc_code` (`-INVALID`, `-UNSUPPORTED`).
pub fn number(m: i64) -> i64 {
    sys::number(m)
}

/// wolf-lang#768 (#739, `[os.signal.send.group]`): one meaning (or `-N`) to every
/// member of group `pgid` (> 1) this process may signal; `os::proc_code`'s
/// codes, as [`send`].
pub fn send_group(pgid: i64, m: i64) -> i64 {
    sys::send_group(pgid, m)
}

/// wolf-lang#768 (#739, `[os.signal.send.all]`): one meaning (or `-N`) to every
/// process this one may signal, itself excepted.
pub fn send_all(m: i64) -> i64 {
    sys::send_all(m)
}

/// wolf-lang#768 (#740, `[os.signal.host]`): the host's last signal number, or
/// `-UNSUPPORTED`.
pub fn last() -> i64 {
    sys::last().map_or(-crate::os::proc_code::UNSUPPORTED, i64::from)
}

/// wolf-lang#768 (`[os.signal.host]`): the C library's real-time range, (0, 0)
/// where there is none, or `Err(UNSUPPORTED)`.
pub fn realtime() -> Result<(i64, i64), i64> {
    sys::realtime()
        .map(|(lo, hi)| (i64::from(lo), i64::from(hi)))
        .ok_or(crate::os::proc_code::UNSUPPORTED)
}

/// wolf-lang#768 (#741, `[os.signal.text]`): the C library's words for one
/// meaning's signal (or `-N`'s), in the C locale; `Err(INVALID)` or
/// `Err(UNSUPPORTED)`.
pub fn text(m: i64) -> Result<String, i64> {
    sys::text(m)
}

/// wolf-lang#789 (#783, `[os.signal.disp.one]`): one meaning in the sending shape
/// — one bit of the table or `-N` — ignored or back to its default;
/// `os::proc_code`'s codes (0 ok, 6 invalid, 5 unsupported, 4 io).
pub fn set_disposition_one(m: i64, d: Disp) -> i64 {
    sys::set_disp_one(m, d)
}

/// wolf-lang#789 (#784, `[os.signal.exit]`): end this process by one meaning's
/// signal; returns only the shape's `INVALID` (or windows' `UNSUPPORTED`).
pub fn exit_signal(m: i64) -> i64 {
    sys::exit_signal(m)
}

/// wolf-lang#1009 (#975, `[os.signal.action.one]`): one meaning's action in the
/// sending shape, read and never changed — `Ok(0)` default, `Ok(1)`
/// ignored, `Ok(2)` another handler; `Err` an `os::proc_code` (6 invalid,
/// 5 unsupported, 4 io with the host's number in `os_error()`).
pub fn action_one(m: i64) -> Result<i64, i64> {
    sys::action_one(m)
}

/// The signal numbers of the meanings in `set`, for a child's hook
/// (wolf-lang#636's spawn `defaults`); 0 slots are unused. Empty on windows.
#[cfg(unix)]
pub fn signals_of(set: i64) -> [i32; LISTENED_COUNT] {
    sys::signals_of(set)
}

/// `os_signal_raise(meaning)` — send one signal to THIS process (the
/// self-send companion to `os_kill`'s send-to-child; the deterministic
/// loopback the witness rides, and a real capability: a program
/// triggering its own reload path). `kill(getpid(), sig)` on unix; the
/// in-process enqueue on windows ([`sys::raise`]). `IO` for anything
/// but one listenable meaning, or a failed send.
pub fn raise(m: i64) -> i64 {
    sys::raise(m)
}

// ---- the C entry surface -------------------------------------------------
//
// The compiled program calls these; codes mirror `sig_code`.

/// `os_signal_listen(set: int) -> () ! {io}` — 0 ok, else io.
#[unsafe(no_mangle)]
pub extern "C" fn __wolf_rt_os_signal_listen(mask: i64) -> i64 {
    listen(mask)
}

/// `os_signal_wait(set: int) -> int ! {io}` — the delivered meaning
/// (>= 0), or a negated code (`-IO`) on failure.
fn __wolf_rt_os_signal_wait_parks(mask: i64) -> i64 {
    wait(mask)
}

/// The exported shim (wolf-lang#896, #683): [`__wolf_rt_os_signal_wait_parks`], then a killed
/// compiled task leaves instead of returning into the program.
#[unsafe(no_mangle)]
pub extern "C" fn __wolf_rt_os_signal_wait(mask: i64) -> i64 {
    let r = __wolf_rt_os_signal_wait_parks(mask);
    // SAFETY: the shim's last step; the body's locals are dropped.
    unsafe { crate::leave_if_killed() };
    r
}

/// `os_signal_raise(sig: int) -> () ! {io}` — 0 ok, else io.
#[unsafe(no_mangle)]
pub extern "C" fn __wolf_rt_os_signal_raise(m: i64) -> i64 {
    raise(m)
}

/// `os_signal_ignore(set: int) -> () ! {io, unsupported}` (wolf-lang#636) — 0 ok,
/// 1 io, 2 unsupported.
#[unsafe(no_mangle)]
pub extern "C" fn __wolf_rt_os_signal_ignore(mask: i64) -> i64 {
    set_disposition(mask, Disp::Ignore)
}

/// `os_signal_default(set: int) -> () ! {io, unsupported}` (wolf-lang#636) — 0
/// ok, 1 io, 2 unsupported.
#[unsafe(no_mangle)]
pub extern "C" fn __wolf_rt_os_signal_default(mask: i64) -> i64 {
    set_disposition(mask, Disp::Default)
}

/// `os_signal_ignore_one(meaning: int) -> () ! {invalid, io,
/// unsupported}` (wolf-lang#789) — 0 ok, else an `os::proc_code`.
#[unsafe(no_mangle)]
pub extern "C" fn __wolf_rt_os_signal_ignore_one(m: i64) -> i64 {
    set_disposition_one(m, Disp::Ignore)
}

/// `os_signal_default_one(meaning: int) -> () ! {invalid, io,
/// unsupported}` (wolf-lang#789) — 0 ok, else an `os::proc_code`.
#[unsafe(no_mangle)]
pub extern "C" fn __wolf_rt_os_signal_default_one(m: i64) -> i64 {
    set_disposition_one(m, Disp::Default)
}

/// `os_signal_action_one(meaning: int) -> int ! {invalid, io,
/// unsupported}` (wolf-lang#1009) — the action (0, 1 or 2), or the negated
/// `os::proc_code`.
#[unsafe(no_mangle)]
pub extern "C" fn __wolf_rt_os_signal_action_one(m: i64) -> i64 {
    match action_one(m) {
        Ok(a) => a,
        Err(c) => -c,
    }
}

/// `os_exit_signal(meaning: int) -> () ! {invalid, unsupported}` (wolf-lang#789)
/// — never returns for a meaning in the shape on unix; else an
/// `os::proc_code`.
#[unsafe(no_mangle)]
pub extern "C" fn __wolf_rt_os_exit_signal(m: i64) -> i64 {
    exit_signal(m)
}

/// `os_signal_poll(set: int) -> int ! {io}` (wolf-lang#636) — the meaning taken
/// (> 0), 0 for none yet, or `-IO`.
#[unsafe(no_mangle)]
pub extern "C" fn __wolf_rt_os_signal_poll(mask: i64) -> i64 {
    poll(mask)
}

/// `os_signal_wait_fd(fd: int, set: int) -> int ! {io, unsupported}`
/// (wolf-lang#725) — the meaning taken (> 0), 0 when `fd` has something to read,
/// or a negated `sig_code`.
fn __wolf_rt_os_signal_wait_fd_parks(fd: i64, mask: i64) -> i64 {
    wait_fd(fd, mask)
}

/// The exported shim (wolf-lang#896, #683): [`__wolf_rt_os_signal_wait_fd_parks`], then a killed
/// compiled task leaves instead of returning into the program.
#[unsafe(no_mangle)]
pub extern "C" fn __wolf_rt_os_signal_wait_fd(fd: i64, mask: i64) -> i64 {
    let r = __wolf_rt_os_signal_wait_fd_parks(fd, mask);
    // SAFETY: the shim's last step; the body's locals are dropped.
    unsafe { crate::leave_if_killed() };
    r
}

/// `os_signal_wait_fds(fds: List[int], set: int, deadline_ms: int) ->
/// (int, int) ! {invalid, io, unsupported}` (wolf-lang#804, wolf-lang#795) — 0 and
/// the pair (index or -1, meaning or 0) through `out`, or an
/// `os::proc_code`. The handles are the `List[int]`'s words, read before
/// the wait.
///
/// # Safety
///
/// `fds` must be a live `List[int]` header; `out` must address 16
/// writable bytes.
unsafe fn __wolf_rt_os_signal_wait_fds_parks(
    fds: i64,
    mask: i64,
    deadline_ms: i64,
    out: i64,
) -> i64 {
    // Copied out before the wait: the list is the program's, and another
    // task may change it while this one is parked.
    let Some(handles) = (unsafe { crate::list::i64_elems(fds) }).map(<[i64]>::to_vec) else {
        return crate::os::proc_code::IO;
    };
    match wait_fds(&handles, mask, deadline_ms) {
        Ok((i, m)) => {
            unsafe { crate::str::write_pair(out, i, m) };
            crate::os::proc_code::OK
        }
        Err(c) => c,
    }
}

/// The exported shim (wolf-lang#896, #683): [`__wolf_rt_os_signal_wait_fds_parks`], then a killed
/// compiled task leaves instead of returning into the program.
///
/// # Safety
///
/// As [`__wolf_rt_os_signal_wait_fds_parks`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __wolf_rt_os_signal_wait_fds(
    fds: i64,
    mask: i64,
    deadline_ms: i64,
    out: i64,
) -> i64 {
    let r = unsafe { __wolf_rt_os_signal_wait_fds_parks(fds, mask, deadline_ms, out) };
    // SAFETY: the shim's last step; the body's locals are dropped.
    unsafe { crate::leave_if_killed() };
    r
}

/// `os_signal_ignored() -> int ! {unsupported}` (wolf-lang#715) — the ignored
/// set (>= 0), or `-UNSUPPORTED` (`sig_code`, 2).
#[unsafe(no_mangle)]
pub extern "C" fn __wolf_rt_os_signal_ignored() -> i64 {
    ignored()
}

/// `os_signal_send(pid: int, meaning: int) -> () ! {denied, invalid, io,
/// not_found, unsupported}` (wolf-lang#715) — 0 ok, else an `os::proc_code`.
#[unsafe(no_mangle)]
pub extern "C" fn __wolf_rt_os_signal_send(pid: i64, m: i64) -> i64 {
    send(pid, m)
}

/// `os_signal_number(meaning: int) -> int ! {invalid, unsupported}`
/// (wolf-lang#715) — the number (> 0), or a negated `os::proc_code`.
#[unsafe(no_mangle)]
pub extern "C" fn __wolf_rt_os_signal_number(m: i64) -> i64 {
    number(m)
}

/// `os_signal_send_group(pgid: int, meaning: int) -> () ! {denied,
/// invalid, io, not_found, unsupported}` (wolf-lang#768) — 0 ok, else an
/// `os::proc_code`.
#[unsafe(no_mangle)]
pub extern "C" fn __wolf_rt_os_signal_send_group(pgid: i64, m: i64) -> i64 {
    send_group(pgid, m)
}

/// `os_signal_send_all(meaning: int) -> () ! {denied, invalid, io,
/// not_found, unsupported}` (wolf-lang#768) — 0 ok, else an `os::proc_code`.
#[unsafe(no_mangle)]
pub extern "C" fn __wolf_rt_os_signal_send_all(m: i64) -> i64 {
    send_all(m)
}

/// `os_signal_last() -> int ! {unsupported}` (wolf-lang#768) — the number (> 0),
/// or `-UNSUPPORTED` (an `os::proc_code`).
#[unsafe(no_mangle)]
pub extern "C" fn __wolf_rt_os_signal_last() -> i64 {
    last()
}

/// `os_signal_realtime() -> (int, int) ! {unsupported}` (wolf-lang#768) — 0 and
/// the pair (first, last) through `out`, or the code.
///
/// # Safety
///
/// `out` must address 16 writable bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __wolf_rt_os_signal_realtime(out: i64) -> i64 {
    match realtime() {
        Ok((lo, hi)) => {
            unsafe { crate::str::write_pair(out, lo, hi) };
            crate::os::proc_code::OK
        }
        Err(c) => c,
    }
}

/// `os_signal_text(meaning: int) -> str ! {invalid, unsupported}`
/// (wolf-lang#768) — 0 and the text's (pointer, length) through `out`, the bytes
/// in the ambient region, or the code.
///
/// # Safety
///
/// `out` must address 16 writable bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __wolf_rt_os_signal_text(m: i64, out: i64) -> i64 {
    match text(m) {
        Ok(t) => {
            let p = crate::str::ambient_copy(t.as_bytes());
            unsafe { crate::str::write_pair(out, p as i64, t.len() as i64) };
            crate::os::proc_code::OK
        }
        Err(c) => c,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::task::{ExitReason, scope};
    use std::sync::atomic::Ordering;

    /// The hub is process-global (one self-pipe, one queue): serialize
    /// the signal tests so one test's delivered meaning can never be
    /// consumed by another's wait.
    static SERIAL: Mutex<()> = Mutex::new(());

    fn serial() -> std::sync::MutexGuard<'static, ()> {
        SERIAL.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// The deterministic loopback (the witness's runtime twin): listen,
    /// self-raise, wait — the meaning comes back. Ten iterations pin
    /// stability without sampling (the #50 lesson: wait, never poll).
    #[test]
    fn self_raise_delivers_the_meaning() {
        let _g = serial();
        assert_eq!(listen(meaning::RELOAD), sig_code::OK);
        for _ in 0..10 {
            assert_eq!(raise(meaning::RELOAD), sig_code::OK);
            assert_eq!(wait(meaning::RELOAD), meaning::RELOAD);
        }
    }

    /// A wait selects only its set: an unrelated delivered meaning stays
    /// queued while a wait for a different meaning blocks past it, then
    /// its own arrival wakes it — and the earlier one is still there.
    #[test]
    fn wait_filters_by_set() {
        let _g = serial();
        assert_eq!(listen(meaning::TERMINATE | meaning::QUIT), sig_code::OK);
        assert_eq!(raise(meaning::TERMINATE), sig_code::OK);
        // Deliver TERMINATE first; a QUIT waiter must not take it.
        // Give the drain thread the QUIT too, then wait for QUIT.
        assert_eq!(raise(meaning::QUIT), sig_code::OK);
        assert_eq!(wait(meaning::QUIT), meaning::QUIT);
        // TERMINATE is still pending for its own waiter.
        assert_eq!(wait(meaning::TERMINATE), meaning::TERMINATE);
    }

    /// The wws shape: a supervisor task parks on the set while a sibling
    /// raises the signal — delivery reaches the parked waiter through
    /// the pool's blocking compensation, no wolf code in a handler.
    #[test]
    fn parked_supervisor_wakes_on_sibling_raise() {
        let _g = serial();
        assert_eq!(listen(meaning::UPGRADE), sig_code::OK);
        let got = std::sync::Arc::new(std::sync::atomic::AtomicI64::new(0));
        let sink = got.clone();
        let r = scope("supervisor", |s| {
            s.spawn("waiter", move |_| {
                let m = wait(meaning::UPGRADE);
                sink.store(m, Ordering::SeqCst);
                ExitReason::Normal
            });
            std::thread::sleep(Duration::from_millis(30)); // let it park
            s.spawn("raiser", |_| {
                assert_eq!(raise(meaning::UPGRADE), sig_code::OK);
                ExitReason::Normal
            });
        });
        assert!(r.is_ok());
        assert_eq!(got.load(Ordering::SeqCst), meaning::UPGRADE);
    }

    /// An empty / all-invalid set never hangs: it is `-IO` at once.
    #[test]
    fn empty_set_is_io_not_a_hang() {
        let _g = serial();
        assert_eq!(wait(0), -sig_code::IO);
    }

    /// Raising an unmapped meaning is `io`, never a send of a wild
    /// signal number.
    #[test]
    fn raise_unmapped_is_io() {
        let _g = serial();
        assert_eq!(raise(999), sig_code::IO);
    }

    /// Determinism (target 4): a self-raised signal under the det
    /// scheduler is EXCLUDED from the recording — a `listen`/`raise`/
    /// `wait` sequence contributes NO signal `sched-ev` (there is no
    /// signal kind), so the stream is byte-identical across runs of the
    /// same seed even though arrival timing is external.
    #[test]
    fn det_excludes_signal_delivery_from_replay() {
        let _g = serial();
        use crate::task::det::{Source, run};
        assert_eq!(listen(meaning::RELOAD), sig_code::OK);
        let stream = |seed: u64| -> String {
            run(Source::Seed(seed), || {
                assert_eq!(raise(meaning::RELOAD), sig_code::OK);
                assert_eq!(wait(meaning::RELOAD), meaning::RELOAD);
            })
            .serialize()
        };
        // Same seed → byte-identical stream (arrival excluded, so it
        // cannot perturb the record).
        assert_eq!(stream(7), stream(7));
    }

    /// The calling thread's mask, as the twenty meanings' signals and a bit
    /// for each that is blocked.
    #[cfg(unix)]
    fn blocked_now() -> Vec<(i64, bool)> {
        // SAFETY: a read of this thread's mask into a zeroed set.
        unsafe {
            let mut cur: libc::sigset_t = std::mem::zeroed();
            libc::pthread_sigmask(libc::SIG_BLOCK, std::ptr::null(), &mut cur);
            MEANINGS
                .iter()
                .filter_map(|&m| Some((m, libc::sigismember(&cur, sys::to_signal(m)?) == 1)))
                .collect()
        }
    }

    /// wolf-lang#1536: a program can be started with signals blocked. A raise
    /// from a thread that blocks the signal is on the queue when it returns,
    /// as any other, and leaves the thread's mask as it was.
    #[cfg(unix)]
    #[test]
    fn a_poll_after_a_raise_of_a_blocked_signal_sees_it() {
        let _g = serial();
        assert_eq!(listen(meaning::BG_READ), sig_code::OK);
        // On a thread of its own, whose mask ends with it.
        std::thread::spawn(|| {
            for sig in [libc::SIGTTIN, libc::SIGTTOU, libc::SIGUSR1] {
                s275_block_here(sig);
            }
            let before = blocked_now();
            assert!(before.contains(&(meaning::BG_READ, true)));
            let mut missed = 0;
            for _ in 0..2000 {
                assert_eq!(raise(meaning::BG_READ), sig_code::OK);
                if poll(meaning::BG_READ) != meaning::BG_READ {
                    missed += 1;
                    let _late = wait(meaning::BG_READ);
                }
            }
            assert_eq!(blocked_now(), before, "the mask is as it was");
            assert_eq!(poll(meaning::BG_READ), 0, "one for each raise");
            assert_eq!(missed, 0, "poll after raise missed {missed} of 2000");
        })
        .join()
        .expect("the row");
        assert_eq!(
            set_disposition(meaning::BG_READ, Disp::Default),
            sig_code::OK
        );
    }

    /// wolf-lang#1536: the raise goes to the calling thread, whether that
    /// blocks the signal or not. A poll sees the other route only when it
    /// wins a race; this handler sees it every time: which thread ran it,
    /// that it had run when the raise returned, and on Linux the kernel's
    /// word for how it was sent, since a signal for the process may also
    /// happen to be given to this thread.
    #[cfg(unix)]
    #[test]
    fn a_raise_goes_to_the_calling_thread() {
        use std::sync::atomic::{AtomicI32, AtomicUsize, Ordering::SeqCst};
        static BY: AtomicUsize = AtomicUsize::new(0);
        static CODE: AtomicI32 = AtomicI32::new(0);
        static RAN: AtomicUsize = AtomicUsize::new(0);
        extern "C" fn note(_: libc::c_int, info: *mut libc::siginfo_t, _: *mut libc::c_void) {
            // SAFETY: the kernel's record, and this thread's own name.
            unsafe {
                CODE.store((*info).si_code, SeqCst);
                BY.store(libc::pthread_self() as usize, SeqCst);
            }
            RAN.fetch_add(1, SeqCst);
        }
        const TRIES: usize = 200;
        /// sigaction(2) on Linux: "sent by tkill(2) or tgkill(2)".
        const SI_TKILL: i32 = -6;
        let _g = serial();
        // SAFETY: a handler of atomic stores alone, on one signal.
        unsafe {
            let mut sa: libc::sigaction = std::mem::zeroed();
            let f: extern "C" fn(libc::c_int, *mut libc::siginfo_t, *mut libc::c_void) = note;
            sa.sa_sigaction = f as usize;
            sa.sa_flags = libc::SA_SIGINFO | libc::SA_RESTART;
            assert_eq!(libc::sigaction(libc::SIGTTIN, &sa, std::ptr::null_mut()), 0);
        }
        let elsewhere = [false, true].map(|blocked| {
            std::thread::spawn(move || {
                if blocked {
                    s275_block_here(libc::SIGTTIN);
                }
                // SAFETY: pthread_self has no preconditions.
                let me = unsafe { libc::pthread_self() } as usize;
                let mut elsewhere = 0;
                for _ in 0..TRIES {
                    BY.store(0, SeqCst);
                    let before = RAN.load(SeqCst);
                    assert_eq!(raise(meaning::BG_READ), sig_code::OK);
                    let here = BY.load(SeqCst) == me;
                    // Let one that is still on its way arrive before the next.
                    let end = std::time::Instant::now() + Duration::from_secs(10);
                    while RAN.load(SeqCst) == before && std::time::Instant::now() < end {
                        std::thread::yield_now();
                    }
                    assert_eq!(RAN.load(SeqCst), before + 1, "one for each raise");
                    let to_a_thread = !cfg!(target_os = "linux") || CODE.load(SeqCst) == SI_TKILL;
                    elsewhere += usize::from(!(here && to_a_thread));
                }
                elsewhere
            })
            .join()
            .expect("the row")
        });
        assert_eq!(
            set_disposition(meaning::BG_READ, Disp::Default),
            sig_code::OK
        );
        assert_eq!(
            elsewhere,
            [0, 0],
            "raises not sent to their thread, of {TRIES} each, open and blocked"
        );
    }

    /// wolf-lang#1536: one that waited on this thread before the raise is
    /// delivered by it too, first, so the meaning comes twice.
    #[cfg(unix)]
    #[test]
    fn a_raise_delivers_one_that_was_waiting_too() {
        let _g = serial();
        assert_eq!(listen(meaning::BG_READ), sig_code::OK);
        std::thread::spawn(|| {
            s275_block_here(libc::SIGTTIN);
            // SAFETY: a signal to this thread, which blocks it.
            assert_eq!(
                unsafe { libc::pthread_kill(libc::pthread_self(), libc::SIGTTIN) },
                0
            );
            assert_eq!(raise(meaning::BG_READ), sig_code::OK);
            let got = [(); 3].map(|()| poll(meaning::BG_READ));
            assert_eq!(got, [meaning::BG_READ, meaning::BG_READ, 0]);
        })
        .join()
        .expect("the row");
        assert_eq!(
            set_disposition(meaning::BG_READ, Disp::Default),
            sig_code::OK
        );
    }

    /// wolf-lang#1536: the raised signal alone is let through. Another that
    /// the thread blocks, and that waits on it, waits on after the raise.
    #[cfg(unix)]
    #[test]
    fn a_raise_lets_no_other_signal_through() {
        let _g = serial();
        assert_eq!(listen(meaning::BG_READ | meaning::BG_WRITE), sig_code::OK);
        std::thread::spawn(|| {
            let waits = |sig| {
                // SAFETY: a read of what waits on this thread.
                unsafe {
                    let mut set: libc::sigset_t = std::mem::zeroed();
                    assert_eq!(libc::sigpending(&mut set), 0);
                    libc::sigismember(&set, sig) == 1
                }
            };
            s275_block_here(libc::SIGTTIN);
            s275_block_here(libc::SIGTTOU);
            // SAFETY: a signal to this thread, which blocks it.
            assert_eq!(
                unsafe { libc::pthread_kill(libc::pthread_self(), libc::SIGTTOU) },
                0
            );
            assert!(waits(libc::SIGTTOU), "it waits before the raise");
            assert_eq!(raise(meaning::BG_READ), sig_code::OK);
            assert!(waits(libc::SIGTTOU), "and after it");
            assert_eq!(poll(meaning::BG_READ), meaning::BG_READ);
            assert_eq!(poll(meaning::BG_WRITE), meaning::BG_WRITE);
        })
        .join()
        .expect("the row");
        assert_eq!(
            set_disposition(meaning::BG_READ | meaning::BG_WRITE, Disp::Default),
            sig_code::OK
        );
    }

    /// wolf-lang#1536: a raise acts whether or not the program listens. A
    /// stop signal it was started with blocked stops it inside the call, and
    /// the call returns once it is continued. In a child, in a group of its
    /// own under this one's session, so that a terminal's stop stops it.
    #[cfg(unix)]
    #[test]
    fn a_raised_stop_stops_a_program_that_blocks_it() {
        use std::os::unix::process::CommandExt as _;
        const NAME: &str = "a_raised_stop_stops_a_program_that_blocks_it";
        const STOPS: [(i64, libc::c_int); 3] = [
            (meaning::SUSPEND, libc::SIGTSTP),
            (meaning::BG_READ, libc::SIGTTIN),
            (meaning::BG_WRITE, libc::SIGTTOU),
        ];
        let say = |what: &str| std::fs::write(std::env::var("WOLF_STOP_SAYS").unwrap(), what);
        if let Ok(i) = std::env::var("WOLF_STOP_CHILD") {
            let (m, _) = STOPS[i.parse::<usize>().unwrap()];
            assert!(
                blocked_now().contains(&(m, true)),
                "started with it blocked"
            );
            say("raising").unwrap();
            assert_eq!(raise(m), sig_code::OK);
            say("went on").unwrap();
            assert!(blocked_now().contains(&(m, true)), "blocked again");
            return;
        }
        for (i, (m, sig)) in STOPS.into_iter().enumerate() {
            let said = std::env::temp_dir().join(format!("wolf-stop-{}-{i}", std::process::id()));
            let mut c = std::process::Command::new(std::env::current_exe().expect("exe"));
            c.args([
                "--exact",
                &format!("signal::tests::{NAME}"),
                "--test-threads=1",
            ])
            .env("WOLF_STOP_CHILD", i.to_string())
            .env("WOLF_STOP_SAYS", &said)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .process_group(0);
            // SAFETY: `sigprocmask` on a stack-local set, which may run
            // between fork and exec.
            unsafe {
                c.pre_exec(move || {
                    let mut set: libc::sigset_t = std::mem::zeroed();
                    libc::sigemptyset(&mut set);
                    libc::sigaddset(&mut set, sig);
                    libc::sigprocmask(libc::SIG_BLOCK, &set, std::ptr::null_mut());
                    Ok(())
                });
            }
            let pid = c.spawn().expect("the child").id() as libc::pid_t;
            // Its next change of state, or none in 20 s.
            let next = || {
                let end = std::time::Instant::now() + Duration::from_secs(20);
                loop {
                    let mut st = 0;
                    // SAFETY: this row's own child.
                    let got =
                        unsafe { libc::waitpid(pid, &mut st, libc::WUNTRACED | libc::WNOHANG) };
                    if got != 0 {
                        assert_eq!(got, pid);
                        return st;
                    }
                    if std::time::Instant::now() > end {
                        // SAFETY: as above.
                        unsafe { libc::kill(pid, libc::SIGKILL) };
                        panic!("meaning {m}: no change of state in 20 s");
                    }
                    std::thread::sleep(Duration::from_millis(2));
                }
            };
            let st = next();
            let at_the_stop = std::fs::read_to_string(&said).unwrap_or_default();
            assert!(
                libc::WIFSTOPPED(st) && libc::WSTOPSIG(st) == sig,
                "meaning {m}: not stopped by it: {st:#x}, it said {at_the_stop:?}"
            );
            assert_eq!(at_the_stop, "raising", "the stop is inside the call");
            // SAFETY: as above.
            unsafe { libc::kill(pid, libc::SIGCONT) };
            let st = next();
            assert!(libc::WIFEXITED(st) && libc::WEXITSTATUS(st) == 0, "{st:#x}");
            assert_eq!(std::fs::read_to_string(&said).unwrap(), "went on");
            let _ = std::fs::remove_file(&said);
        }
    }

    /// wolf-lang#636: the five new meanings ride the self-pipe by INDEX — BG_WRITE
    /// (128, the old control bit) and CHILD (256, past a byte) come back
    /// as themselves, and the trampoline sees SIGINT as INTERRUPT.
    #[cfg(unix)]
    #[test]
    fn new_meanings_round_trip_by_index() {
        let _g = serial();
        let set = meaning::INTERRUPT | meaning::BG_WRITE | meaning::CHILD;
        assert_eq!(listen(set), sig_code::OK);
        for m in [meaning::INTERRUPT, meaning::BG_WRITE, meaning::CHILD] {
            assert_eq!(raise(m), sig_code::OK);
            assert_eq!(wait(m), m, "meaning {m}");
        }
        // Leave SIGINT and SIGTTOU as the harness found them.
        assert_eq!(
            set_disposition(meaning::INTERRUPT | meaning::BG_WRITE, Disp::Default),
            sig_code::OK
        );
    }

    /// wolf-lang#636 (`[os.signal.poll]`): poll never waits — 0 with nothing
    /// queued, the meaning once one is, then 0 again; the set filters.
    #[cfg(unix)]
    #[test]
    fn poll_takes_what_arrived_and_never_waits() {
        let _g = serial();
        assert_eq!(listen(meaning::SUSPEND | meaning::BG_READ), sig_code::OK);
        assert_eq!(poll(meaning::SUSPEND), 0);
        assert_eq!(raise(meaning::BG_READ), sig_code::OK);
        // wolf-lang#715 (#691): no sleep — the poll reads the pipe itself.
        assert_eq!(poll(meaning::BG_READ | meaning::SUSPEND), meaning::BG_READ);
        assert_eq!(poll(meaning::BG_READ), 0);
        assert_eq!(poll(0), -sig_code::IO);
        assert_eq!(
            set_disposition(meaning::SUSPEND | meaning::BG_READ, Disp::Default),
            sig_code::OK
        );
    }

    /// wolf-lang#636 (`[os.signal.disp]`): an ignored INTERRUPT is not delivered
    /// (the process lives through its own SIGINT and nothing queues), and
    /// a child started now inherits the ignore across exec — SigIgn bit
    /// 1 in its /proc row — while a LISTENED one would come back default.
    #[cfg(target_os = "linux")]
    #[test]
    fn ignore_survives_and_is_inherited_listen_is_not() {
        let _g = serial();
        let sigint_bit = 1u64 << (libc::SIGINT - 1);
        let child_ign = || -> u64 {
            let out = std::process::Command::new("grep")
                .args(["SigIgn", "/proc/self/status"])
                .output()
                .expect("grep runs");
            let t = String::from_utf8_lossy(&out.stdout);
            u64::from_str_radix(t.split_whitespace().nth(1).expect("a SigIgn row"), 16)
                .expect("hex")
        };
        assert_eq!(
            set_disposition(meaning::INTERRUPT, Disp::Ignore),
            sig_code::OK
        );
        assert_eq!(raise(meaning::INTERRUPT), sig_code::OK);
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(
            poll(meaning::INTERRUPT),
            0,
            "an ignored meaning queues nothing"
        );
        assert_ne!(
            child_ign() & sigint_bit,
            0,
            "ignored stays ignored across exec"
        );
        assert_eq!(listen(meaning::INTERRUPT), sig_code::OK);
        assert_eq!(
            child_ign() & sigint_bit,
            0,
            "listened becomes default across exec"
        );
        assert_eq!(
            set_disposition(meaning::INTERRUPT, Disp::Default),
            sig_code::OK
        );
    }

    /// wolf-lang#636: a disposition call with an empty set, or a bit outside the
    /// meanings, changes nothing and is `IO` — wolf-lang#715: `USER` (512) is a
    /// meaning now; `KILL` (send-only) and a bit past the table are not.
    #[test]
    fn disposition_of_a_bad_set_is_io() {
        let _g = serial();
        assert_eq!(set_disposition(0, Disp::Ignore), sig_code::IO);
        assert_eq!(set_disposition(meaning::KILL, Disp::Default), sig_code::IO);
        assert_eq!(set_disposition(1 << 40, Disp::Default), sig_code::IO);
        assert_eq!(
            set_disposition(meaning::RELOAD | (1 << 28), Disp::Ignore),
            sig_code::IO
        );
        assert_eq!(set_disposition(-1, Disp::Ignore), sig_code::IO);
    }

    /// wolf-lang#715 (#679, `[os.signal.set]`): one shape rule for every set —
    /// a listen of a set holding a bit that is not a listenable meaning
    /// is `IO` (it answered ok before, the bit dropped), and so are
    /// wait and poll of one; raise takes one listenable meaning.
    #[test]
    fn a_bit_outside_the_listenable_meanings_is_io_everywhere() {
        let _g = serial();
        for bad in [
            0,
            1 << 20,
            1 << 27,
            1 << 28,
            1 << 40,
            -1,
            meaning::RELOAD | (1 << 30),
        ] {
            assert_eq!(listen(bad), sig_code::IO, "listen {bad}");
            assert_eq!(poll(bad), -sig_code::IO, "poll {bad}");
            assert_eq!(wait(bad), -sig_code::IO, "wait {bad}");
        }
        for bad in [0, 3, meaning::KILL, meaning::STOP, 1 << 40, -16] {
            assert_eq!(raise(bad), sig_code::IO, "raise {bad}");
        }
        assert!(listenable_set(meaning::LISTENABLE));
        assert!(!listenable_set(meaning::SENDABLE));
    }

    /// wolf-lang#715 (#679): the eleven new catchable meanings ride the self-pipe
    /// by index, and each one's real signal reaches the trampoline.
    #[cfg(unix)]
    #[test]
    fn the_eleven_new_meanings_round_trip() {
        let _g = serial();
        let set = meaning::USER
            | meaning::ALARM
            | meaning::BROKEN_PIPE
            | meaning::ABORT
            | meaning::CONTINUE
            | meaning::RESIZE
            | meaning::URGENT
            | meaning::VIRTUAL_ALARM
            | meaning::PROFILE_ALARM
            | meaning::CPU_LIMIT
            | meaning::FILE_LIMIT;
        assert_eq!(listen(set), sig_code::OK);
        let mut m = meaning::USER;
        while m <= meaning::FILE_LIMIT {
            assert_eq!(raise(m), sig_code::OK);
            assert_eq!(poll(m), m, "meaning {m}");
            m <<= 1;
        }
        assert_eq!(set_disposition(set, Disp::Default), sig_code::OK);
    }

    /// wolf-lang#715 (#691, `[os.signal.poll]`): a poll right after a raise sees
    /// it — 2,000 rounds of 2,000, where trunk answered 0 in all of them.
    #[cfg(unix)]
    #[test]
    fn poll_right_after_raise_never_misses() {
        let _g = serial();
        assert_eq!(listen(meaning::INTERRUPT), sig_code::OK);
        let mut missed = 0;
        for _ in 0..2000 {
            assert_eq!(raise(meaning::INTERRUPT), sig_code::OK);
            if poll(meaning::INTERRUPT) != meaning::INTERRUPT {
                missed += 1;
                let _late = wait(meaning::INTERRUPT);
            }
        }
        assert_eq!(missed, 0, "poll after raise missed {missed} of 2000");
        assert_eq!(
            set_disposition(meaning::INTERRUPT, Disp::Default),
            sig_code::OK
        );
    }

    /// wolf-lang#715 (#691): a raise from a thread that blocks the signal still
    /// arrives.
    #[cfg(unix)]
    #[test]
    fn raise_from_a_thread_that_blocks_it_still_arrives() {
        let _g = serial();
        assert_eq!(listen(meaning::ALARM), sig_code::OK);
        // SAFETY: this thread's own mask, put back below.
        unsafe {
            let mut set: libc::sigset_t = std::mem::zeroed();
            let mut old: libc::sigset_t = std::mem::zeroed();
            libc::sigemptyset(&mut set);
            libc::sigaddset(&mut set, libc::SIGALRM);
            libc::pthread_sigmask(libc::SIG_BLOCK, &set, &mut old);
            for _ in 0..50 {
                assert_eq!(raise(meaning::ALARM), sig_code::OK);
                assert_eq!(wait(meaning::ALARM), meaning::ALARM);
            }
            libc::pthread_sigmask(libc::SIG_SETMASK, &old, std::ptr::null_mut());
        }
        assert_eq!(set_disposition(meaning::ALARM, Disp::Default), sig_code::OK);
    }

    /// wolf-lang#715 (#681, `[os.signal.ignored]`): the read follows the
    /// disposition and changes nothing.
    #[cfg(unix)]
    #[test]
    fn ignored_reads_the_disposition() {
        let _g = serial();
        let before = ignored();
        assert!(before >= 0 && before & !meaning::LISTENABLE == 0);
        assert_eq!(set_disposition(meaning::USER, Disp::Ignore), sig_code::OK);
        assert_ne!(ignored() & meaning::USER, 0);
        assert_eq!(
            ignored() & meaning::USER,
            meaning::USER,
            "a read changes nothing"
        );
        assert_eq!(listen(meaning::USER), sig_code::OK);
        assert_eq!(ignored() & meaning::USER, 0, "a listen ends the ignore");
        assert_eq!(set_disposition(meaning::USER, Disp::Default), sig_code::OK);
        assert_eq!(ignored() & meaning::USER, 0);
    }

    /// wolf-lang#715 (#141, `[os.signal.send]`): the shape, then the host.
    #[cfg(unix)]
    #[test]
    fn send_rows() {
        use crate::os::proc_code;
        let _g = serial();
        let me = i64::from(std::process::id());
        assert_eq!(send(me, 0), proc_code::OK, "kill -0 of this process");
        // wolf-lang#768: a negative meaning is a host number now, so the shape
        // rows hold `-N` past the host's last (never `-2`, which is
        // SIGINT to this very process).
        let past = -(last() + 1);
        for (pid, m) in [
            (0, 0),
            (-1, 0),
            (me, 3),
            (me, 1 << 28),
            (i64::MAX, 0),
            (me, past),
            (me, i64::MIN),
        ] {
            assert_eq!(send(pid, m), proc_code::INVALID, "send({pid}, {m})");
        }
        // A pid no process has: the largest a pid_t holds.
        assert_eq!(send(i64::from(i32::MAX), 0), proc_code::NOT_FOUND);
        // A child ended by a sent TERMINATE.
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let pid = i64::from(child.id());
        assert_eq!(send(pid, meaning::TERMINATE), proc_code::OK);
        use std::os::unix::process::ExitStatusExt as _;
        assert_eq!(child.wait().unwrap().signal(), Some(libc::SIGTERM));
        // And one ended by KILL, a send-only meaning.
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        assert_eq!(send(i64::from(child.id()), meaning::KILL), proc_code::OK);
        assert_eq!(child.wait().unwrap().signal(), Some(libc::SIGKILL));
    }

    /// wolf-lang#768 (#739, `[os.signal.send.group]`, `[os.signal.send.all]`):
    /// the shape rows, decided before the host — nothing is sent. Group
    /// 1 and below are `invalid` (`kill`'s -1 is every process, not
    /// group 1). Live sends are witnessed only inside a container
    /// (wolf_driver's `group_lanes`), never from a test on a host.
    #[cfg(unix)]
    #[test]
    fn group_and_all_shape_rows() {
        use crate::os::proc_code;
        let past = -(last() + 1);
        for (g, m) in [
            (1, 0),
            (0, 0),
            (-5, 0),
            (i64::from(i32::MAX) + 1, 0),
            (2, 3),
            (2, 1 << 28),
            (2, past),
            (2, i64::MIN),
        ] {
            assert_eq!(send_group(g, m), proc_code::INVALID, "send_group({g}, {m})");
        }
        for m in [3, 1 << 28, past, i64::MIN, -(1 << 40)] {
            assert_eq!(send_all(m), proc_code::INVALID, "send_all({m})");
        }
        // A group no process leads: the largest a pid_t holds.
        assert_eq!(
            send_group(i64::from(i32::MAX), 0),
            proc_code::NOT_FOUND,
            "signal 0 to a group nobody leads"
        );
    }

    /// wolf-lang#768 (#762, `[os.term.group]`): the shape rows only — the test
    /// process is never moved.
    #[cfg(unix)]
    #[test]
    fn set_pgid_shape_rows() {
        use crate::os::proc_code;
        for g in [-1, i64::MIN, i64::from(i32::MAX) + 1] {
            assert_eq!(crate::term::set_pgid(g), Err(proc_code::INVALID), "{g}");
        }
    }

    /// wolf-lang#768 (#740, `[os.signal.host]`): the last number, the real-time
    /// range and how a meaning or `-N` resolves, as wolf-lang#759 measured them.
    #[cfg(unix)]
    #[test]
    fn host_numbers() {
        use crate::os::proc_code;
        let last = last();
        let (lo, hi) = realtime().expect("a measured host");
        #[cfg(target_os = "linux")]
        {
            assert_eq!(last, 64);
            assert_eq!(hi, 64);
            assert!(lo == 34 || lo == 35, "glibc 34, musl 35: {lo}");
        }
        #[cfg(target_os = "macos")]
        {
            assert_eq!(last, 31);
            assert_eq!((lo, hi), (0, 0));
        }
        assert!(last > 0 && (lo, hi) <= (last, last));
        assert_eq!(sys::host_signal(-1, true), Ok(1));
        assert_eq!(
            sys::host_signal(-last, true),
            Ok(libc::c_int::try_from(last).unwrap())
        );
        assert_eq!(sys::host_signal(-(last + 1), true), Err(proc_code::INVALID));
        assert_eq!(sys::host_signal(0, true), Ok(0));
        assert_eq!(sys::host_signal(0, false), Err(proc_code::INVALID));
        assert_eq!(sys::host_signal(meaning::KILL, true), Ok(libc::SIGKILL));
    }

    /// wolf-lang#768 (#741, `[os.signal.text]`): the C library's words, as wolf-lang#759's
    /// tables recorded them (docs/s240/ev/*/sigtab-*-C.txt); the shape
    /// rows `invalid`.
    #[cfg(unix)]
    #[test]
    fn text_rows() {
        use crate::os::proc_code;
        #[cfg(all(target_os = "linux", target_env = "gnu"))]
        {
            assert_eq!(text(meaning::RELOAD).unwrap(), "Hangup");
            assert_eq!(text(meaning::TERMINATE).unwrap(), "Terminated");
            assert_eq!(text(meaning::KILL).unwrap(), "Killed");
            assert_eq!(text(-34).unwrap(), "Real-time signal 0");
        }
        #[cfg(target_os = "macos")]
        {
            assert_eq!(text(meaning::RELOAD).unwrap(), "Hangup: 1");
            assert_eq!(text(meaning::KILL).unwrap(), "Killed: 9");
        }
        for i in 0..MEANING_COUNT {
            assert!(!text(1 << i).unwrap().is_empty(), "bit {i}");
        }
        // wolf-lang#789 (#787): signal 0 has words, the C library's.
        #[cfg(all(target_os = "linux", target_env = "gnu"))]
        assert_eq!(text(0).unwrap(), "Unknown signal 0");
        let zero = text(0).expect("signal 0's words");
        assert!(!zero.is_empty());
        eprintln!("REPORT os_signal_text(0) = {zero:?}");
        for bad in [3, 1 << 28, -(last() + 1), i64::MIN] {
            assert_eq!(text(bad), Err(proc_code::INVALID), "text {bad}");
        }
    }

    /// wolf-lang#789 (#783, `[os.signal.disp.one]`): the sending shape's rows —
    /// 0, two bits, past the table, a host number past the last, and
    /// `KILL` and `STOP` by bit or by number are `INVALID` and change
    /// nothing; a host number with no meaning is set and read back with
    /// `sigaction`; glibc's own 32 is the host's refusal, `IO`. (The fault
    /// meanings are the stack guard's, and `exit_signal` ends the process:
    /// both are the driver's container witnesses, `signal_gaps_lanes.rs`.)
    #[cfg(unix)]
    #[test]
    fn disposition_one_rows() {
        use crate::os::proc_code;
        let _g = serial();
        let disp = |sig: libc::c_int| -> libc::sighandler_t {
            // SAFETY: a read-only sigaction query into a zeroed struct.
            unsafe {
                let mut old: libc::sigaction = std::mem::zeroed();
                assert_eq!(libc::sigaction(sig, std::ptr::null(), &mut old), 0);
                old.sa_sigaction
            }
        };
        for bad in [
            0,
            3,
            1 << 28,
            meaning::KILL,
            meaning::STOP,
            -9,
            -i64::from(libc::SIGSTOP),
            -(last() + 1),
            i64::MIN,
        ] {
            for d in [Disp::Ignore, Disp::Default] {
                assert_eq!(
                    set_disposition_one(bad, d),
                    proc_code::INVALID,
                    "one {bad} {d:?}"
                );
            }
        }
        // (`KILL` and `STOP` are in `os_exit_signal`'s shape: they would
        // end or stop this test, so only the shape's refusals run here.)
        for bad in [0, 3, 1 << 28, -(last() + 1), i64::MIN] {
            assert_eq!(exit_signal(bad), proc_code::INVALID, "exit {bad}");
        }
        #[cfg(target_os = "linux")]
        {
            let rt = libc::SIGRTMIN() + 6;
            assert_eq!(
                set_disposition_one(-i64::from(rt), Disp::Ignore),
                proc_code::OK
            );
            assert_eq!(disp(rt), libc::SIG_IGN, "a host number ignored");
            assert_eq!(
                set_disposition_one(-i64::from(rt), Disp::Default),
                proc_code::OK
            );
            assert_eq!(disp(rt), libc::SIG_DFL, "and back to the default");
        }
        // wolf-lang#847 (#812, `[os.signal.host.reserved]`): the C library's numbers
        // are refused by name, `invalid` (until wolf-lang#847 glibc's `sigaction`
        // refused 32 and 33 as `io`), and so is an end by one.
        #[cfg(target_os = "linux")]
        for n in 32..libc::SIGRTMIN() {
            let m = -i64::from(n);
            assert_eq!(
                set_disposition_one(m, Disp::Ignore),
                proc_code::INVALID,
                "the C library keeps {n} for itself"
            );
            assert_eq!(
                set_disposition_one(m, Disp::Default),
                proc_code::INVALID,
                "the C library keeps {n} for itself"
            );
            assert_eq!(exit_signal(m), proc_code::INVALID, "no end by {n}");
        }
        // A listenable meaning by its number is the set call's.
        let usr1 = -i64::from(libc::SIGUSR1);
        assert_eq!(set_disposition_one(usr1, Disp::Ignore), proc_code::OK);
        assert_eq!(disp(libc::SIGUSR1), libc::SIG_IGN);
        assert_eq!(
            set_disposition_one(meaning::USER, Disp::Default),
            proc_code::OK
        );
        assert_eq!(disp(libc::SIGUSR1), libc::SIG_DFL);
    }

    /// wolf-lang#715 (`[os.signal.number]`): one meaning's number, the table's
    /// last bit included; anything else `-INVALID`.
    #[cfg(unix)]
    #[test]
    fn number_rows() {
        use crate::os::proc_code;
        assert_eq!(number(meaning::INTERRUPT), i64::from(libc::SIGINT));
        assert_eq!(number(meaning::KILL), 9);
        assert_eq!(number(meaning::BAD_SYSCALL), i64::from(libc::SIGSYS));
        assert_eq!(number(meaning::USER), i64::from(libc::SIGUSR1));
        for bad in [0, 3, 1 << 28, -1] {
            assert_eq!(number(bad), -proc_code::INVALID, "number {bad}");
        }
        let mut seen = std::collections::HashSet::new();
        for i in 0..MEANING_COUNT {
            let n = number(1 << i);
            assert!(n > 0 && seen.insert(n), "bit {i}: {n}");
        }
    }

    /// A pipe whose two ends are in the fs table: (read handle, write
    /// handle) — the descriptor `wait_fd` waits on.
    #[cfg(unix)]
    fn table_pipe() -> (i64, i64) {
        let (r, w) = std::io::pipe().expect("pipe");
        let rf = std::fs::File::from(std::os::fd::OwnedFd::from(r));
        let wf = std::fs::File::from(std::os::fd::OwnedFd::from(w));
        (crate::fs::mint_file(rf), crate::fs::mint_file(wf))
    }

    /// wolf-lang#725 (#719, `[os.signal.wait.fd]`): input waiting answers 0 and
    /// reads nothing; a meaning already delivered answers the meaning
    /// first, even with input waiting; the shape rule and a forged
    /// handle are `-IO`.
    #[cfg(unix)]
    #[test]
    fn wait_fd_answers_input_or_the_meaning() {
        use std::io::{Read as _, Write as _};
        let _g = serial();
        assert_eq!(listen(meaning::RESIZE), sig_code::OK);
        let (r, w) = table_pipe();
        assert_eq!(wait_fd(r, 0), -sig_code::IO, "empty set");
        assert_eq!(wait_fd(r, 1 << 20), -sig_code::IO, "KILL is not listenable");
        assert_eq!(wait_fd(1 << 40, meaning::RESIZE), -sig_code::IO, "forged");
        crate::fs::with_handle(w, |f| (&*f).write_all(b"k").unwrap()).unwrap();
        assert_eq!(wait_fd(r, meaning::RESIZE), 0, "input waiting");
        assert_eq!(
            wait_fd(r, meaning::RESIZE),
            0,
            "still waiting: nothing was read"
        );
        assert_eq!(raise(meaning::RESIZE), sig_code::OK);
        assert_eq!(
            wait_fd(r, meaning::RESIZE),
            meaning::RESIZE,
            "the meaning wins"
        );
        let mut b = [0u8; 1];
        crate::fs::with_handle(r, |f| (&*f).read_exact(&mut b).unwrap()).unwrap();
        assert_eq!(&b, b"k");
        assert_eq!(crate::fs::__wolf_rt_fs_close(w), 0);
        assert_eq!(crate::fs::__wolf_rt_fs_close(r), 0);
        assert_eq!(
            set_disposition(meaning::RESIZE, Disp::Default),
            sig_code::OK
        );
    }

    /// wolf-lang#1011 (its macOS run): the verdict on a parked
    /// wait's wakes. A hosted runner's stall delays one wait now and then:
    /// 1 of 200 over 50 ms in trunk's macOS job of 2026-10-23 (run
    /// 39990785067, before wolf-lang#1011), and again at wolf-lang#1011's labelled head, while
    /// the distribution on a development host is the same at trunk and the head (median
    /// 2.5 ms, longest 3.4 ms in 4,000 waits each; wolf-lang#1011's notes).
    /// What the row guards — a wake with no timer — moves every wait when it
    /// regresses: a fallback timer puts the median at its period, and a lost
    /// wake parks for ever. So: at most 2 of the waits over 50 ms, none over
    /// 1 s, and the median under 25 ms, each failure named. What this gives
    /// up: a race that delays 1% or fewer of wakes past 50 ms passes. The
    /// count line, written to standard error past libtest's capture whenever
    /// a wait is over 50 ms, is where such a race stays visible.
    #[cfg(unix)]
    fn wake_verdict(row: &str, took: &[Duration]) {
        use std::io::Write as _;
        let ms = |d: &Duration| d.as_secs_f64() * 1000.0;
        let mut sorted = took.to_vec();
        sorted.sort();
        let median = sorted[sorted.len() / 2];
        let longest = sorted[sorted.len() - 1];
        let slow: Vec<String> = took
            .iter()
            .filter(|d| **d > Duration::from_millis(50))
            .map(|d| format!("{:.1} ms", ms(d)))
            .collect();
        let line = format!(
            "{row}: {} of {} waits took over 50 ms [{}] (at most 2), the median {:.2} ms (under \
             25), the longest {:.2} ms (at most 1,000)",
            slow.len(),
            took.len(),
            slow.join(", "),
            ms(&median),
            ms(&longest)
        );
        if !slow.is_empty() {
            let mut err = std::io::stderr().lock();
            let _ = writeln!(err, "REPORT {line}");
        }
        assert!(slow.len() <= 2, "the count: {line}");
        assert!(longest <= Duration::from_secs(1), "none over 1 s: {line}");
        assert!(median < Duration::from_millis(25), "the median: {line}");
    }

    /// wolf-lang#725: a signal sent from another thread while the wait is parked
    /// on an empty descriptor wakes it promptly (no timer: the delivery
    /// path writes the wait's pipe), 200 rounds, judged by
    /// [`wake_verdict`] (wolf-lang#1011); and end of input (the write end
    /// closed) answers 0.
    #[cfg(unix)]
    #[test]
    fn wait_fd_wakes_for_a_signal_while_parked() {
        let _g = serial();
        assert_eq!(listen(meaning::USER), sig_code::OK);
        let (r, w) = table_pipe();
        let mut took = Vec::with_capacity(200);
        for _ in 0..200 {
            let t = std::thread::spawn(|| {
                std::thread::sleep(Duration::from_millis(2));
                // SAFETY: a process-directed signal to ourselves.
                unsafe { libc::kill(libc::getpid(), libc::SIGUSR1) };
            });
            let t0 = std::time::Instant::now();
            assert_eq!(wait_fd(r, meaning::USER), meaning::USER);
            took.push(t0.elapsed());
            t.join().unwrap();
        }
        wake_verdict("wait_fd_wakes_for_a_signal_while_parked", &took);
        assert_eq!(crate::fs::__wolf_rt_fs_close(w), 0);
        assert_eq!(wait_fd(r, meaning::USER), 0, "end of input is ready");
        assert_eq!(set_disposition(meaning::USER, Disp::Default), sig_code::OK);
    }

    /// wolf-lang#804 (#795, `[os.signal.wait.fds]`): over two pipes — the
    /// deadline (-1, 0) after it passed, the poll (deadline 0) at once,
    /// the lowest ready index, the meaning before the input; a deadline
    /// below -1 `invalid`, a bad set and a forged handle `io`.
    #[cfg(unix)]
    #[test]
    fn wait_fds_answers_the_deadline_an_index_or_the_meaning() {
        use crate::os::proc_code;
        use std::io::Write as _;
        let _g = serial();
        assert_eq!(listen(meaning::RESIZE), sig_code::OK);
        let (r0, w0) = table_pipe();
        let (r1, w1) = table_pipe();
        let t0 = std::time::Instant::now();
        assert_eq!(wait_fds(&[r0, r1], meaning::RESIZE, 25), Ok((-1, 0)));
        let took = t0.elapsed();
        assert!(
            took >= Duration::from_millis(25),
            "the deadline passed: {took:?}"
        );
        let t0 = std::time::Instant::now();
        assert_eq!(wait_fds(&[r0, r1], meaning::RESIZE, 0), Ok((-1, 0)));
        assert!(
            t0.elapsed() < Duration::from_millis(20),
            "a poll never parks"
        );
        assert_eq!(
            wait_fds(&[], meaning::RESIZE, 0),
            Ok((-1, 0)),
            "no descriptors"
        );
        crate::fs::with_handle(w1, |f| (&*f).write_all(b"b").unwrap()).unwrap();
        assert_eq!(wait_fds(&[r0, r1], meaning::RESIZE, -1), Ok((1, 0)));
        crate::fs::with_handle(w0, |f| (&*f).write_all(b"a").unwrap()).unwrap();
        assert_eq!(
            wait_fds(&[r0, r1], meaning::RESIZE, 0),
            Ok((0, 0)),
            "the lowest"
        );
        assert_eq!(raise(meaning::RESIZE), sig_code::OK);
        assert_eq!(
            wait_fds(&[r0, r1], meaning::RESIZE, -1),
            Ok((-1, meaning::RESIZE)),
            "the meaning wins"
        );
        assert_eq!(
            wait_fds(&[r0], meaning::RESIZE, -2),
            Err(proc_code::INVALID)
        );
        assert_eq!(wait_fds(&[r0], 0, 5), Err(proc_code::IO), "empty set");
        assert_eq!(
            wait_fds(&[r0], meaning::RESIZE, -2),
            Err(proc_code::INVALID)
        );
        assert_eq!(
            wait_fds(&[r0, 1 << 40], meaning::RESIZE, 5),
            Err(proc_code::IO)
        );
        for h in [w0, r0, w1, r1] {
            assert_eq!(crate::fs::__wolf_rt_fs_close(h), 0);
        }
        assert_eq!(
            set_disposition(meaning::RESIZE, Disp::Default),
            sig_code::OK
        );
    }

    /// wolf-lang#848 (#818, `[os.signal.wait.write]`): bit 62 asks for write
    /// readiness — an empty pipe's write end answers at once, a full one
    /// (non-blocking, filled to `busy`) waits out the deadline, and a byte
    /// read makes room; the write interest and a read interest in one list
    /// answer the lowest ready index.
    #[cfg(unix)]
    #[test]
    fn wait_fds_answers_write_readiness() {
        let _g = serial();
        assert_eq!(listen(meaning::RESIZE), sig_code::OK);
        let (r, w) = table_pipe();
        assert_eq!(split_write_interest(w | WAIT_WRITE), (w, true));
        assert_eq!(split_write_interest(-5), (-5, false));
        assert_eq!(wait_fds(&[w | WAIT_WRITE], meaning::RESIZE, 0), Ok((0, 0)));
        assert_eq!(crate::fs_gaps::__wolf_rt_fs_set_nonblock(w, 1), 0);
        let chunk = crate::list::from_bytes(&[b'x'; 4096]) as i64;
        let mut out = [0i64; 1];
        // SAFETY: a live List[byte] and an 8-byte slot.
        while unsafe { crate::fs_gaps::__wolf_rt_fs_write_some(w, chunk, out.as_mut_ptr() as i64) }
            == 0
        {}
        let t0 = std::time::Instant::now();
        assert_eq!(
            wait_fds(&[w | WAIT_WRITE], meaning::RESIZE, 25),
            Ok((-1, 0))
        );
        assert!(
            t0.elapsed() >= Duration::from_millis(25),
            "the deadline passed"
        );
        assert_eq!(
            wait_fds(&[w | WAIT_WRITE, r], meaning::RESIZE, 0),
            Ok((1, 0)),
            "the full pipe's reader is ready, its writer is not"
        );
        let mut buf = [0u8; 8192];
        crate::fs::with_handle(r, |f| {
            use std::io::Read as _;
            (&*f).read_exact(&mut buf).unwrap()
        })
        .unwrap();
        assert_eq!(
            wait_fds(&[w | WAIT_WRITE], meaning::RESIZE, 1000),
            Ok((0, 0)),
            "room made"
        );
        for h in [w, r] {
            assert_eq!(crate::fs::__wolf_rt_fs_close(h), 0);
        }
        assert_eq!(
            set_disposition(meaning::RESIZE, Disp::Default),
            sig_code::OK
        );
    }

    /// [`wait_fd`] has no deadline: its answer, or the meaning that a
    /// thread raises after 3 s when nothing else ended it.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn wait_fd_or_give_up(r: i64) -> i64 {
        let (done, wait) = std::sync::mpsc::channel::<()>();
        let t = std::thread::spawn(move || {
            if wait.recv_timeout(Duration::from_secs(3)).is_err() {
                assert_eq!(raise(meaning::RESIZE), sig_code::OK);
            }
        });
        let got = wait_fd(r, meaning::RESIZE);
        let _ = done.send(());
        t.join().unwrap();
        got
    }

    /// wolf-lang#1484: a named FIFO whose last writer closed, never written or
    /// read to its last byte, is the end of input to both descriptor waits;
    /// so is one whose writer leaves during the park, and the lowest ready
    /// index still wins. An open, empty FIFO waits its deadline out.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn the_descriptor_waits_answer_a_fifos_end() {
        use crate::ready::tests::{fifo, put_byte, read_some, shut};
        let _g = serial();
        assert_eq!(listen(meaning::RESIZE), sig_code::OK);
        let (live, live_w) = fifo();
        let t0 = std::time::Instant::now();
        assert_eq!(wait_fds(&[live], meaning::RESIZE, 60), Ok((-1, 0)));
        assert!(t0.elapsed() >= Duration::from_millis(60));
        let (never, w) = fifo();
        shut(w);
        let (drained, w) = fifo();
        put_byte(w);
        assert_eq!(read_some(drained), 1);
        shut(w);
        for r in [never, drained] {
            assert_eq!(wait_fds(&[live, r], meaning::RESIZE, 3000), Ok((1, 0)));
            assert_eq!(wait_fds(&[live, r], meaning::RESIZE, 0), Ok((1, 0)));
            assert_eq!(wait_fd_or_give_up(r), 0);
        }
        assert_eq!(
            wait_fds(&[live, never, drained], meaning::RESIZE, 0),
            Ok((1, 0)),
            "the lowest"
        );
        assert_eq!(
            wait_fds(&[never, live_w | WAIT_WRITE], meaning::RESIZE, 0),
            Ok((0, 0)),
            "beside a write element"
        );
        assert_eq!(raise(meaning::RESIZE), sig_code::OK);
        assert_eq!(
            wait_fds(&[never], meaning::RESIZE, 3000),
            Ok((-1, meaning::RESIZE)),
            "the meaning wins"
        );
        for alone in [false, true] {
            let (r, w) = fifo();
            let t = std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(50));
                shut(w);
            });
            if alone {
                assert_eq!(wait_fd_or_give_up(r), 0, "the writer left in the park");
            } else {
                assert_eq!(wait_fds(&[r], meaning::RESIZE, 3000), Ok((0, 0)));
            }
            t.join().unwrap();
            shut(r);
        }
        for h in [live, live_w, never, drained] {
            shut(h);
        }
        assert_eq!(
            set_disposition(meaning::RESIZE, Disp::Default),
            sig_code::OK
        );
    }

    /// wolf-lang#1484: a meaning raised while a wait is parked on an open, empty
    /// FIFO ends the park, as it does on a pipe.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn a_meaning_ends_a_park_on_a_fifo() {
        use crate::ready::tests::{fifo, shut};
        let _g = serial();
        assert_eq!(listen(meaning::RESIZE), sig_code::OK);
        let (r, w) = fifo();
        for _ in 0..20 {
            let t = std::thread::spawn(|| {
                std::thread::sleep(Duration::from_millis(2));
                assert_eq!(raise(meaning::RESIZE), sig_code::OK);
            });
            assert_eq!(
                wait_fds(&[r], meaning::RESIZE, 5000),
                Ok((-1, meaning::RESIZE))
            );
            t.join().unwrap();
        }
        shut(r);
        shut(w);
        assert_eq!(
            set_disposition(meaning::RESIZE, Disp::Default),
            sig_code::OK
        );
    }

    // ---- wolf-lang#1011 (wolf-lang#1006): the drain thread's end -----------------
    //
    // The hub is process-global, and a red row here leaves it with no
    // drain thread for the rest of the binary (every later wait would
    // park for ever), so each row's scenario runs alone in a child of
    // this test binary (`WOLF_S275_CHILD` names it), as `os.rs` and
    // `net.rs` re-run theirs, killed by its pid at a 30 s cap. The races
    // are stood in for by `sys::hook` (cfg(test) only): the park for a
    // fork's hold may leave an errno, the drain thread's next poll may
    // answer one, and a signal can be aimed at the drain thread itself.

    /// Run the test `name` of this module alone in a child of this binary
    /// and answer its exit code (`None`: killed at the cap) and its output.
    #[cfg(unix)]
    fn s275_in_a_child(name: &str) -> (Option<i32>, String) {
        use std::process::{Command, Stdio};
        let mut child = Command::new(std::env::current_exe().expect("exe"))
            .args([
                "--exact",
                &format!("signal::tests::{name}"),
                "--nocapture",
                "--test-threads=1",
            ])
            .env("WOLF_S275_CHILD", name)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("re-exec");
        let cap = std::time::Instant::now() + Duration::from_secs(30);
        let code = loop {
            if let Some(st) = child.try_wait().expect("the child's status") {
                break st.code();
            }
            if std::time::Instant::now() > cap {
                // The child this row started, by its pid.
                let _ = child.kill();
                break None;
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        let out = child.wait_with_output().expect("the child's output");
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        (code, text)
    }

    /// The row in the parent: its scenario in a child, which must pass. The
    /// parent holds the signal rows' lock while the child runs,
    /// so the child's start never overlaps another signal row's timing.
    #[cfg(unix)]
    fn s275_row(name: &str, scenario: fn()) {
        if std::env::var("WOLF_S275_CHILD").as_deref() == Ok(name) {
            scenario();
            return;
        }
        let _g = serial();
        let (code, out) = s275_in_a_child(name);
        assert_eq!(
            code,
            Some(0),
            "{name}, in a child of the test binary (None: killed at the 30 s cap):\n{out}"
        );
    }

    /// Wait (bounded, 10 s) until `done`; false at the bound.
    #[cfg(unix)]
    fn s275_until(done: impl Fn() -> bool) -> bool {
        let cap = std::time::Instant::now() + Duration::from_secs(10);
        while !done() {
            if std::time::Instant::now() > cap {
                return false;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        true
    }

    /// Whether `m` is on the hub's queue (nothing is drained by the look).
    #[cfg(unix)]
    fn s275_queued(m: i64) -> bool {
        let h = HUB.get().expect("the hub");
        h.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .queue
            .contains(&m)
    }

    /// Block `sig` on the calling thread.
    #[cfg(unix)]
    fn s275_block_here(sig: libc::c_int) {
        // SAFETY: a zeroed sigset filled by sigemptyset/sigaddset; this
        // thread's own mask.
        unsafe {
            let mut set: libc::sigset_t = std::mem::zeroed();
            libc::sigemptyset(&mut set);
            libc::sigaddset(&mut set, sig);
            libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut());
        }
    }

    /// wolf-lang#1006, the race itself: a fork holds the drain thread in
    /// its poll, a signal interrupts the poll (EINTR), the thread parks for
    /// the hold, and the park leaves an errno before the unpark — EAGAIN,
    /// the futex's answer pelt#103's strace caught on linux, then EINVAL, which
    /// no host's poll retries, so the row asks the read's order on every
    /// host whatever the park leaves. The thread must take the poll's own
    /// errno, go on, and move the signal's byte onto the queue. Until wolf-lang#1011
    /// it read the park's errno and ended (pelt#98: every later
    /// `os_signal_wait` parked for ever).
    #[cfg(unix)]
    #[test]
    fn s275_a_poll_interrupted_in_a_forks_hold_keeps_the_drain_thread() {
        s275_row(
            "s275_a_poll_interrupted_in_a_forks_hold_keeps_the_drain_thread",
            || {
                use sys::hook;
                assert_eq!(listen(meaning::RELOAD), sig_code::OK);
                for clobber in [libc::EAGAIN, libc::EINVAL] {
                    sys::fork_hold();
                    assert_eq!(
                        hook::reader_state(),
                        hook::HELD,
                        "the fork holds the drain thread"
                    );
                    let parks = hook::PARKS.load(Ordering::SeqCst);
                    hook::PARK_ERRNO.store(clobber, Ordering::SeqCst);
                    hook::POLL_ERRNO.store(libc::EINTR, Ordering::SeqCst);
                    hook::signal_reader(libc::SIGHUP);
                    assert!(
                        s275_until(|| hook::PARKS.load(Ordering::SeqCst) > parks),
                        "the drain thread came back from its poll and parked for the hold"
                    );
                    sys::fork_release();
                    let went_on = s275_until(|| {
                        s275_queued(meaning::RELOAD) || hook::reader_state() == hook::GONE
                    });
                    hook::PARK_ERRNO.store(0, Ordering::SeqCst);
                    assert!(
                        went_on && s275_queued(meaning::RELOAD),
                        "the drain thread moved the signal's byte after the fork's hold, the \
                         park leaving errno {clobber} (state {}, 5 = gone: it read the park's \
                         errno for the poll's EINTR, wolf-lang#1006)",
                        hook::reader_state()
                    );
                    assert_ne!(hook::reader_state(), hook::GONE, "the drain thread runs");
                    assert_eq!(wait(meaning::RELOAD), meaning::RELOAD);
                }
            },
        );
    }

    /// A transient poll failure (the host's poll(2) could not allocate:
    /// ENOMEM on linux, EAGAIN on macOS) is not the drain thread's end: it
    /// goes on and moves the next byte. Until wolf-lang#1011 any errno but EINTR
    /// ended it.
    #[cfg(unix)]
    #[test]
    fn s275_a_transient_poll_failure_keeps_the_drain_thread() {
        s275_row(
            "s275_a_transient_poll_failure_keeps_the_drain_thread",
            || {
                use sys::hook;
                assert_eq!(listen(meaning::RELOAD), sig_code::OK);
                assert!(s275_until(
                    || hook::READER_PTHREAD.load(Ordering::SeqCst) != 0
                ));
                hook::POLL_ERRNO.store(hook::SHORT, Ordering::SeqCst);
                hook::signal_reader(libc::SIGHUP);
                let went_on = s275_until(|| {
                    s275_queued(meaning::RELOAD) || hook::reader_state() == hook::GONE
                });
                assert!(
                    went_on && s275_queued(meaning::RELOAD),
                    "the drain thread moved the byte after a transient poll failure (state {}, 5 = \
                     gone)",
                    hook::reader_state()
                );
                assert_eq!(wait(meaning::RELOAD), meaning::RELOAD);
            },
        );
    }

    /// A drain thread that ends for good (its poll answers EBADF) is never
    /// silent: a wait parked on the hub's condvar wakes, makes the thread
    /// again, and takes a signal that only the new thread can move (RELOAD
    /// is blocked on the waiter's thread and on this one). Until wolf-lang#1011 the
    /// thread left READER_UP true, so nothing made another and the wait
    /// parked for ever.
    #[cfg(unix)]
    #[test]
    fn s275_a_drain_thread_that_ends_is_made_again() {
        s275_row("s275_a_drain_thread_that_ends_is_made_again", || {
            use sys::hook;
            assert_eq!(listen(meaning::RELOAD | meaning::UPGRADE), sig_code::OK);
            assert!(s275_until(
                || hook::READER_PTHREAD.load(Ordering::SeqCst) != 0
            ));
            let first = hook::STARTS.load(Ordering::SeqCst);
            let (tx, rx) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                s275_block_here(libc::SIGHUP);
                let _ = tx.send(wait(meaning::RELOAD));
            });
            // Let the waiter park (either order is the same answer).
            std::thread::sleep(Duration::from_millis(100));
            s275_block_here(libc::SIGHUP);
            hook::POLL_ERRNO.store(libc::EBADF, Ordering::SeqCst);
            // The poll comes back (an UPGRADE byte for the next thread),
            // answers EBADF, and the thread ends.
            hook::signal_reader(libc::SIGUSR2);
            let again =
                s275_until(|| hook::STARTS.load(Ordering::SeqCst) > first && sys::running());
            // SAFETY: a signal to this process, which listens for it.
            unsafe { libc::kill(libc::getpid(), libc::SIGHUP) };
            let got = rx.recv_timeout(Duration::from_secs(10));
            assert!(
                again,
                "a new drain thread after the first ended (state {}, running {})",
                hook::reader_state(),
                sys::running()
            );
            assert_eq!(
                got,
                Ok(meaning::RELOAD),
                "the wait parked when the drain thread ended took RELOAD"
            );
            assert_eq!(
                poll(meaning::UPGRADE),
                meaning::UPGRADE,
                "the poke's byte moved too"
            );
        });
    }

    /// wolf-lang#1053 (wolf-lang#1022), the cause: a fork's release that lands in the
    /// gap between the drain thread's failed claim (a fork held it as it came
    /// back from its poll) and its next step. Until wolf-lang#1053 that step was a
    /// second look at the state: it read the release's POLLING, and the
    /// thread went to work with the state still saying "in its kernel wait",
    /// so the next fork's hold claimed it there and forked while it moved
    /// bytes under the hub lock; the child copied the lock held and waited
    /// for ever at its first use (`fork_child_pipes`), and the parent's reap
    /// never ended (the drain row's rc=124 on CI). The row stops the thread
    /// in the gap (`sys::hook`), releases the hold there, and lets it go: on
    /// its way to work its state must read LOOPING, and a second hold made
    /// while it is there must wait until it is back in its poll. The thread
    /// then moves the signal's byte.
    #[cfg(unix)]
    #[test]
    fn s284_a_release_in_the_claims_gap_never_lets_a_fork_claim_a_working_drain_thread() {
        s275_row(
            "s284_a_release_in_the_claims_gap_never_lets_a_fork_claim_a_working_drain_thread",
            || {
                use sys::hook;
                assert_eq!(listen(meaning::RELOAD), sig_code::OK);
                assert!(s275_until(
                    || hook::READER_PTHREAD.load(Ordering::SeqCst) != 0
                ));
                hook::GAP_ARMED.store(true, Ordering::SeqCst);
                hook::WORK_ARMED.store(true, Ordering::SeqCst);
                sys::fork_hold();
                assert_eq!(
                    hook::reader_state(),
                    hook::HELD,
                    "the fork holds the drain thread"
                );
                // The signal brings the thread back from its poll (EINTR, or
                // its byte if it lands before the poll), into the hold.
                hook::signal_reader(libc::SIGHUP);
                assert!(
                    s275_until(|| hook::IN_GAP.load(Ordering::SeqCst)),
                    "the drain thread came back from its poll and found the hold (state {})",
                    hook::reader_state()
                );
                sys::fork_release();
                hook::GAP_GO.store(true, Ordering::SeqCst);
                assert!(
                    s275_until(|| hook::AT_WORK.load(Ordering::SeqCst)),
                    "the drain thread went on after the release (state {})",
                    hook::reader_state()
                );
                let seen = hook::WORK_STATE.load(Ordering::SeqCst);
                // The next fork's hold, on another thread, while the drain
                // thread is at work: it must not claim it there.
                let (tx, rx) = std::sync::mpsc::channel();
                let holder = std::thread::spawn(move || {
                    sys::fork_hold();
                    let _ = tx.send(hook::reader_state());
                });
                let claimed_at_work = rx.recv_timeout(Duration::from_millis(300));
                hook::WORK_GO.store(true, Ordering::SeqCst);
                let claimed_in_poll = match claimed_at_work {
                    Ok(_) => None,
                    Err(_) => rx.recv_timeout(Duration::from_secs(10)).ok(),
                };
                holder.join().expect("the holder");
                sys::fork_release();
                assert!(
                    claimed_at_work.is_err() && seen == hook::LOOPING,
                    "a fork's hold claimed the drain thread at work, its state reading {seen} \
                     (2 = at work, 3 = in its poll) after a release in the gap of its failed \
                     claim: the fork would copy the hub lock held (wolf-lang#1022)"
                );
                assert_eq!(
                    claimed_in_poll,
                    Some(hook::HELD),
                    "the second hold claimed the thread once it was back in its poll"
                );
                assert_eq!(wait(meaning::RELOAD), meaning::RELOAD);
            },
        );
    }

    /// wolf-lang#1009 (#975): the action query's shape rows (0, two bits, past the
    /// table: `invalid`), and KILL's answer — linux reads the default,
    /// Darwin refuses the GET (`io`, EINVAL beside it); nothing moves.
    #[cfg(unix)]
    #[test]
    fn the_action_query_reads_and_refuses_by_shape() {
        action_query_rows();
    }

    /// The query rows read the process's dispositions before and after
    /// the query, so a signal test that moves one between the two reads
    /// (`the_eleven_new_meanings_round_trip` listens on BROKEN_PIPE) would
    /// fail them though nothing is wrong.
    #[cfg(unix)]
    fn action_query_rows() {
        use crate::os::proc_code;
        let _g = serial();
        assert_eq!(action_one(0), Err(proc_code::INVALID));
        assert_eq!(action_one(3), Err(proc_code::INVALID));
        assert_eq!(action_one(1 << 28), Err(proc_code::INVALID));
        assert_eq!(action_one(-1_099_511_627_776), Err(proc_code::INVALID));
        let before = ignored();
        let kill = action_one(meaning::KILL);
        #[cfg(target_os = "linux")]
        assert_eq!(kill, Ok(0));
        #[cfg(target_vendor = "apple")]
        {
            assert_eq!(kill, Err(proc_code::IO));
            assert_eq!(crate::fs::__wolf_rt_os_error(), i64::from(libc::EINVAL));
        }
        let _ = kill;
        assert_eq!(ignored(), before, "a query moves no disposition");
    }

    /// The query rows wait for the lock every signal test that moves a
    /// disposition holds: run on another thread while this test holds it,
    /// they do not finish until it is released. (The straddle itself, a
    /// move between the rows' two reads, is a few microseconds wide and is
    /// not reproduced; this row checks what rules it out.)
    #[cfg(unix)]
    #[test]
    fn the_action_query_waits_for_the_signal_lock() {
        let held = serial();
        let (tx, rx) = std::sync::mpsc::channel();
        let rows = std::thread::spawn(move || {
            action_query_rows();
            let _ = tx.send(());
        });
        assert!(
            rx.recv_timeout(std::time::Duration::from_secs(1)).is_err(),
            "the action query rows finished while another signal test held the lock"
        );
        drop(held);
        rows.join()
            .expect("the action query rows pass once the lock is free");
    }
}
