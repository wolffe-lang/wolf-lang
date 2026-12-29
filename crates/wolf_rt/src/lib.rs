//! The wolf runtime (c07) — links into USER programs, not the compiler.
//!
//! Contract, by law: pay-for-what-you-use; no global GC, no mandatory
//! background threads; a wolf binary that never spawns is a C binary. May
//! depend on `wolf_span` at most, nothing else in the workspace —
//! `cargo xtask deps-check` enforces it. Deterministic-scheduler hooks
//! (`9c337ba`) are part of this crate's v1 spec surface.

// wolf-lang#847 (wolf-lang#815): an inherited descriptor made an fs handle —
// `[os.proc.adopt]`.
pub mod adopt;
// wolf-lang#627 (#411): the bulk byte scan over a `List[byte]`, `[mem.list.bytes]`.
pub mod bytes;
// wolf-lang#847 (wolf-lang#811): the core limit, and an end that dumps no core —
// `[os.proc.core]`.
pub mod coredump;
// `[os.clock.cpu]` (wolf-std#207): processor time.
pub mod cputime;
// wolf-lang#651 (wolf-lang#534): replacing the running program and removing a
// variable — `[os.proc.exec]`, `[os.env.unset]`.
pub mod exec;
// wolf-lang#803: a child that keeps running wolf code — `[os.proc.fork]`.
pub mod fork;
pub mod fs;
// wolf-lang#712 (wolf-lang#346, #698, #699, #700, #702, #704): the calls that
// change a file without writing its bytes, and the umask — `[os.fs.mode]`,
// `[os.fs.create.mode]`, `[os.fs.symlink]`, `[os.fs.link]`, `[os.fs.times]`,
// `[os.fs.truncate]`, `[os.fs.umask]`.
pub mod fs_change;
// wolf-lang#804 (wolf-lang#796, #797): the atomic save's two syncs and
// the canonical path — `[os.fs.sync]`, `[os.fs.realpath]`.
pub mod fs_save;
// wolf-lang#848 (wolf-lang#820, #818): access(2), the advisory lock, the handle's
// full record, the fifo, and the non-blocking write — `[os.fs.access]`,
// `[os.fs.lock]`, `[os.fs.fstat.record]`, `[os.fs.mkfifo]`,
// `[os.fs.nonblock]`.
pub mod fs_gaps;
// wolf-lang#1034 (wolf-lang#707, #1029, #1030, #1031, #1033): the descriptor walk —
// calls relative to a held directory and the mode set on a handle —
// `[os.fs.at]` and its clauses, `[os.fs.mode.fd]`.
pub mod fs_at;
pub mod fs_cursor;
pub mod fs_stream;
mod fs_stream_host;
// wolf-lang#847 (wolf-lang#819): which OS and architecture the program runs on, as
// the kernel answers — `[os.uname]`.
pub mod host;
// wolf-lang#668 (wolf-lang#661): the table behind `fs_open`'s and the net
// calls' handles — numbers never reused, storage always.
pub(crate) mod handles;
// `[conc.task.helper]`: the one place where the runtime starts its own threads.
pub(crate) mod helper;
// wolf-lang#747 (wolf-lang#633, #701, #742): who the process runs as, a file's
// owner, and the drop — `[os.proc.ids]`, `[os.proc.ids.set]`,
// `[os.fs.owner]`.
pub mod ids;
pub mod io;
// The `3f4a007` json query kernels (c26's last crossing): the HAND MIRROR
// of `wolf_mem::json` — the locked graph keeps the reference out of
// reach, the driver's `json_parity` test keeps the copies from
// drifting (the fmtspec precedent).
#[doc(hidden)]
pub mod debug_layout;
pub mod json;
pub mod list;
// The wolf-lang#324 keyed store (`[type.map]`): the list buffer discipline
// under a linear-scan key lookup, one entry layout on both tiers.
#[cfg(all(test, target_os = "linux"))]
mod borrowed_start_rows;
#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
mod helper_rows;
pub mod map;
#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
mod mapped_spawn_rows;
// `[os.proc.start]`: a child that borrows this process until it runs its program.
#[cfg(target_os = "linux")]
mod borrowed_start;
// wolf-lang#1578: a mapped spawn without the fork, where the child cannot tell.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
mod direct_spawn;
pub mod native;
pub mod net;
pub mod os;
#[cfg(feature = "payload-observe")]
#[doc(hidden)]
pub mod payload_observer;

// Shared container source calls this seam in hosted and freestanding builds.
// The normal runtime has no observation code or state.
#[inline(always)]
pub(crate) fn observe_payload_copy(_elements: u64) {
    #[cfg(feature = "payload-observe")]
    payload_observer::copy(_elements);
}
// wolf-lang#1243: hidden `pidfd_spawnp`/`pidfd_getpid` that answer as an
// absent call does, so a spawning program built on glibc 2.39 imports
// neither and starts on older glibc.
pub(crate) mod pidfd_absent;
// wolf-lang#1009 (wolf-lang#921, #922): the calling process's root and nice value —
// `[os.proc.chroot]`, `[os.proc.priority]`.
pub mod procattr;
// Profile counters (`9f7bdfe`). Present in the archive always, referenced
// only by `--profile-gen` builds — `--gc-sections` drops them from
// every other binary, so the never-required posture costs nothing.
pub mod prof;
// wolf-lang#1273: the two entries published for a second implementation,
// `[abi.native.host]`; every other entry stays internal until v1.
pub mod published;
// `[abi.native.region]`: the region entries published beside them.
pub mod published_region;
// The native `Pool[T]` (wolf-lang#442): a generational slot arena and the
// `handle T` word that names a slot without addressing it.
pub mod pool;
pub mod quarantine;
// The OS random source (`54857aa`, #143): OS-provided entropy or a TRAP —
// no userspace generator, no seeding, no fallback. NOT linux-gated:
// the call has no concurrency-layer dependency, so the macOS/Windows
// arms compile and unit-test on the host matrix today; compiled-
// program delivery follows the backend port (`[os.random.platform]`).
pub mod random;
// The io reactor (`bcbae98`) shares the task layer's platform posture:
// epoll on linux (the campaign floor), kqueue on macOS since `7a77edd`, and
// `WSAPoll` on windows since wolf-lang#218 — each port promised by the
// reactor's interface, readiness adapted underneath (`Interest`/
// `Ready` unchanged). IOCP (the completion-port rung: async fs, the
// scale story) is later work, behind the same seam.
#[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
pub mod reactor;
// `[os.net.resolve]`, `[os.net.connect.addrs]`, `[os.net.io.until]`: the
// bounded resolver, the numeric dial and the absolute-end park loop.
pub mod resolve;
// wolf-lang#240 (#127): the reactor's LEVEL-TRIGGERED sibling — `poll(2)` /
// `WSAPoll` over a borrowed set, for `net_wait`. Separate from the
// reactor on purpose: it disturbs no task registration, and it
// compiles on every host with a libc (freebsd included, where the
// reactor's poller is not written).
#[cfg(any(unix, windows))]
pub(crate) mod poll;
pub(crate) mod scratch;
// wolf-lang#779 (wolf-lang#778): the runtime's own descriptors (the signal hub's
// pipes, the readiness set's) never take a closed 0, 1 or 2.
#[cfg(unix)]
pub(crate) mod stdfd;
// wolf-lang#1077 (wolf-lang#1051): glibc's arena limit, settled before any thread
// runs the program, so glibc never reads the CPU count on a closed 0–2.
pub(crate) mod arena;
// Signal RECEPTION (`d99d81a`, #126): the meaning-based receive surface
// over the self-pipe/sigaction trampoline (linux at `d99d81a`, macOS since
// `7a77edd` — `pipe` + FD_CLOEXEC where pipe2 does not exist, spec
// `[os.signal.platform]`'s pre-authorized widening) and over
// `SetConsoleCtrlHandler` on windows (wolf-lang#218 — the console-control
// mapping the same clause spec'd). Rides the task layer's platform
// gate; BSD delivery widens later (a NAMED stop).
#[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
pub mod signal;
// wolf-lang#1102, the one wait (`[os.ready.wait]`, `[os.ready.set]`): one wait over
// the fs and net tables and the signal set, every ready entry answered;
// served on linux and macOS, refused by name elsewhere.
pub mod ready;
// wolf-lang#1009 (wolf-lang#686): the record of the file system that holds a path —
// `[os.fs.statfs]`.
pub mod statfs;
pub mod str;
// wolf-lang#636 (wolf-lang#622): the controlling terminal — its foreground
// process group and its mode (canonical, echo, signals, vmin/vtime).
pub mod term;
pub mod time;
// The task layer opened on linux, crossed
// to macOS at `7a77edd` (the stack plumbing — mmap/madvise/guard-fault
// reporting — already carried macOS arms, and the pool is POSIX
// pthreads), and to windows at wolf-lang#218 (Win32 threads on the kernel's
// own reserve-and-guard stacks, the guard reporter a vectored
// exception handler — task/stack_win.rs). Other hosts compile
// wolf_rt without it; freebsd widens this gate next.
#[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
pub mod task;

/// A wait the program asked for by name — `time_sleep_ms`, `net_wait`,
/// the dial — on a thread that may be a pool worker: where the task
/// layer exists the pool compensates for it as for any runtime wait
/// (wolf-lang#716, wolf-lang#713); elsewhere there is no pool to tell.
pub(crate) fn host_wait<R>(f: impl FnOnce() -> R) -> R {
    #[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
    {
        task::compensated(f)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
    {
        f()
    }
}

/// A killed compiled task leaves at the exit of a runtime call that parks
/// (wolf-lang#896, wolf-lang#683): [`task::leave_if_killed`] where the task layer
/// exists; elsewhere no task runs a compiled body, so there is nothing to
/// leave and this is nothing (the `host_wait` posture, above).
///
/// # Safety
///
/// As [`task::leave_if_killed`]'s: the calling shim's last step, with
/// nothing in its frame left to drop.
#[inline]
pub(crate) unsafe fn leave_if_killed() {
    #[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
    // SAFETY: the caller's contract, passed on.
    unsafe {
        task::leave_if_killed()
    }
}

/// `time_sleep_ms`'s sleep (wolf-lang#896, wolf-lang#683): one its proc's kill ends
/// where the task layer exists ([`task::sleep_unless_killed`]); the host's
/// sleep elsewhere, as before.
pub(crate) fn sleep_unless_killed(d: std::time::Duration) {
    #[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
    {
        task::sleep_unless_killed(d)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
    {
        std::thread::sleep(d)
    }
}
