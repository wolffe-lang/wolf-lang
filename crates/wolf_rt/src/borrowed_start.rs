//! A child that borrows this process's memory until it runs its program
//! (`[os.proc.start]`), on linux, with any C library.
//!
//! `fork` copies the page tables, so its price grows with this process, and a
//! kernel that counts the copy refuses a large one. `clone` with `CLONE_VM`
//! and `CLONE_VFORK` copies nothing: the child runs in this memory and the
//! starting thread waits until the child has run its program or ended
//! (vfork(2)). So the child is held to rules a forked one is not:
//!
//! - **What it reads** is made before it exists: paths, words, environment,
//!   map, options. It allocates nothing and takes no lock.
//! - **What it calls** is the kernel, through `syscall(2)`, and nothing of the
//!   C library's that keeps state. A panic would unwind through the parent's
//!   memory, so it indexes nothing and its arithmetic wraps.
//! - **What it writes** is its own stack, [`Child::error`], and, through that
//!   wrapper, the starting thread's `errno`, which is put back.
//! - **Where it runs** is a stack of its own ([`Stack`]): clone(2) rules out
//!   the caller's while the memory is shared.
//! - **No handler of this process runs in it.** Every signal is blocked from
//!   before it exists until each handler is back at its default
//!   ([`forget_handlers`]). Its table is a copy (`CLONE_SIGHAND` is not
//!   given), so this process's own is not touched.
//!
//! When the host refuses the child, that is the answer. Nothing here starts a
//! program any other way.

use crate::os::{ExecPlan, InheritFd, JobOpts, MAX_FD_PAIRS, ignored_faults};
use std::ffi::{c_int, c_long, c_void};
use std::io::Error;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicI32, Ordering};

/// What a start is asked for.
pub(crate) struct Ask<'a> {
    pub plan: &'a ExecPlan,
    pub map: &'a [(InheritFd, Option<InheritFd>)],
    pub opts: &'a JobOpts,
    /// How the null device is opened on 0 when the map leaves 0 out.
    pub input: c_int,
}

/// Start `ask`'s program: the child's id, once it runs its program, or why
/// nothing was started: the host makes no child, or no stack for one, or the
/// child could not do a step or run its program.
pub(crate) fn start(ask: &Ask<'_>) -> Result<libc::pid_t, Error> {
    let stack = Stack::new()?;
    let mut child = Child {
        ask,
        faults: ignored_faults(),
        mask: 0,
        error: AtomicI32::new(0),
    };
    let flags = libc::CLONE_VM | libc::CLONE_VFORK | libc::SIGCHLD;
    // SAFETY: `errno` is this thread's. The child runs `run` on a stack of its
    // own over `child`, which outlives it: `clone` returns once the child has
    // left this memory. The mask is this thread's, put back before anything
    // else runs.
    let (pid, refused) = unsafe {
        let errno = libc::__errno_location();
        let was = *errno;
        child.mask = set_mask(ALL);
        let pid = libc::clone(run, stack.top(), flags, (&raw mut child).cast());
        let refused = *errno;
        let pid = if pid < 0 {
            libc::clone(run, stack.top(), libc::SIGCHLD, (&raw mut child).cast())
        } else {
            pid
        };
        set_mask(child.mask);
        *errno = was;
        (pid, refused)
    };
    stack.note_depth();
    if pid < 0 {
        return Err(Error::from_raw_os_error(refused));
    }
    match child.error.load(Ordering::Acquire) {
        0 => Ok(pid),
        e => {
            reap(pid);
            Err(Error::from_raw_os_error(e))
        }
    }
}

/// Wait for a child that said why it ended.
fn reap(pid: libc::pid_t) {
    // SAFETY: a blocking wait for this process's own child.
    while unsafe { libc::waitpid(pid, null_mut(), 0) } < 0
        && Error::last_os_error().raw_os_error() == Some(libc::EINTR)
    {}
}

// ------------------------------------------------------------- its stack --

/// The child's stack: mapped for one start, with a page below it that can be
/// neither read nor written, so a child that runs past the end is ended by a
/// fault and writes over nothing.
///
/// The size is fixed. It fits because nothing on it grows with what is asked:
/// the largest local is [`place`]'s list of [`MAX_FD_PAIRS`] numbers, 256
/// bytes, the calls are a few deep, and words, environment, `PATH` and map
/// are read where the parent made them. A row measures the depth.
struct Stack {
    base: *mut c_void,
    guard: usize,
}

pub(crate) const STACK: usize = 32 * 1024;

impl Stack {
    fn new() -> Result<Stack, Error> {
        // SAFETY: a new private mapping, whose lowest page is then closed.
        unsafe {
            let guard = libc::sysconf(libc::_SC_PAGESIZE) as usize;
            let base = libc::mmap(
                null_mut(),
                guard + STACK,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_STACK,
                -1,
                0,
            );
            if base == libc::MAP_FAILED {
                return Err(Error::last_os_error());
            }
            let stack = Stack { base, guard };
            if libc::mprotect(base, guard, libc::PROT_NONE) != 0 {
                return Err(Error::last_os_error());
            }
            stack.paint();
            Ok(stack)
        }
    }

    /// One past its highest byte: it grows down on every host this runs on.
    fn top(&self) -> *mut c_void {
        // SAFETY: the end of the mapping.
        unsafe { self.base.byte_add(self.guard + STACK) }
    }

    #[cfg(not(test))]
    fn paint(&self) {}
    #[cfg(not(test))]
    fn note_depth(&self) {}

    #[cfg(test)]
    fn paint(&self) {
        // SAFETY: the open part of this mapping, which no child has yet.
        unsafe { std::ptr::write_bytes(self.base.byte_add(self.guard).cast::<u8>(), PAINT, STACK) };
    }

    #[cfg(test)]
    fn note_depth(&self) {
        // SAFETY: as `paint`, and the child has left it.
        let left = unsafe {
            std::slice::from_raw_parts(self.base.byte_add(self.guard).cast::<u8>(), STACK)
        };
        let clean = left.iter().take_while(|&&b| b == PAINT).count();
        steps::DEEPEST.fetch_max(STACK - clean, Ordering::Relaxed);
    }
}

#[cfg(test)]
const PAINT: u8 = 0xa5;

impl Drop for Stack {
    fn drop(&mut self) {
        // SAFETY: this mapping, which no child has any more.
        unsafe { libc::munmap(self.base, self.guard + STACK) };
    }
}

// -------------------------------------------------- the child, start to end --

struct Child<'a> {
    ask: &'a Ask<'a>,
    /// The fault signals this process ignores: the runtime's handler holds
    /// them, so they do not look ignored to the host.
    faults: [c_int; 2],
    /// The starting thread's mask, and so the program's.
    mask: u64,
    /// Why the program does not run; 0 while nothing has failed.
    error: AtomicI32,
}

/// One call to the kernel. A word a call does not take is not read.
unsafe fn host(call: c_long, a: usize, b: usize, c: usize, d: usize) -> c_long {
    // SAFETY: the caller's.
    unsafe { libc::syscall(call, a, b, c, d) }
}

/// The last call's number for why it failed.
fn why() -> c_int {
    // SAFETY: the starting thread's word, which only the child uses now.
    unsafe { *libc::__errno_location() }
}

extern "C" fn run(child: *mut c_void) -> c_int {
    // SAFETY: `start`'s record, alive and changed by nobody until this child
    // has left the memory.
    let child = unsafe { &*child.cast_const().cast::<Child<'_>>() };
    // SAFETY: this is the child, on its own stack, with every signal blocked.
    let failed = unsafe { steps_to_the_program(child) };
    child.error.store(failed, Ordering::Release);
    // SAFETY: ends this child alone: it is a process of its own.
    unsafe { host(libc::SYS_exit_group, 127, 0, 0, 0) };
    127
}

/// Everything between the child's first instruction and its program; the
/// host's number for the step that failed.
unsafe fn steps_to_the_program(child: &Child<'_>) -> c_int {
    let ask = child.ask;
    // SAFETY: calls on this child's own state, over the parent's live records.
    unsafe {
        for sig in child.faults {
            if sig != 0 {
                dispose(sig, libc::SIG_IGN);
            }
        }
        if !options(ask.opts) || !place(ask.map, ask.input) {
            return why();
        }
        #[cfg(test)]
        for_the_rows();
        forget_handlers();
        set_mask(child.mask);
        ask.plan.run_with(|path, argv, envp| {
            host(
                libc::SYS_execve,
                path as usize,
                argv as usize,
                envp as usize,
                0,
            );
            why()
        })
    }
}

/// What a job start asks for, in `[os.proc.job]`'s order. `SIGTTOU` is
/// blocked, so the terminal is the child's to hand over.
unsafe fn options(opts: &JobOpts) -> bool {
    // SAFETY: calls on this child's own state.
    unsafe {
        if opts.session && host(libc::SYS_setsid, 0, 0, 0, 0) < 0 {
            return false;
        }
        if opts.group >= 0 && host(libc::SYS_setpgid, 0, opts.group as usize, 0, 0) < 0 {
            return false;
        }
        if let Some(tty) = opts.tty {
            let group = host(libc::SYS_getpgid, 0, 0, 0, 0) as libc::pid_t;
            let at = &raw const group;
            if host(
                libc::SYS_ioctl,
                tty as usize,
                libc::TIOCSPGRP as usize,
                at as usize,
                0,
            ) < 0
            {
                return false;
            }
        }
        for sig in opts.defaults {
            if sig > 0 {
                dispose(sig, libc::SIG_DFL);
            }
        }
        match opts.dir {
            Some(dir) => host(libc::SYS_fchdir, dir as usize, 0, 0, 0) >= 0,
            None => true,
        }
    }
}

/// The map, each source first copied clear of every target, so that no write
/// is over a source still to be read; then the null device on 0 when the map
/// leaves 0 out.
unsafe fn place(map: &[(InheritFd, Option<InheritFd>)], input: c_int) -> bool {
    let mut copies = [-1 as InheritFd; MAX_FD_PAIRS];
    // SAFETY: calls on this child's own descriptors.
    unsafe {
        for (copy, &(_, source)) in copies.iter_mut().zip(map) {
            if let Some(source) = source {
                *copy = clear_of(source, map);
                if *copy < 0 {
                    return false;
                }
            }
        }
        for (&copy, &(target, source)) in copies.iter().zip(map) {
            if source.is_none() {
                host(libc::SYS_close, target as usize, 0, 0, 0);
                continue;
            }
            if host(libc::SYS_dup3, copy as usize, target as usize, 0, 0) < 0 {
                return false;
            }
            host(libc::SYS_close, copy as usize, 0, 0, 0);
        }
        if map.iter().any(|&(target, _)| target == 0) {
            return true;
        }
        let path = c"/dev/null".as_ptr() as usize;
        let null = host(
            libc::SYS_openat,
            libc::AT_FDCWD as usize,
            path,
            input as usize,
            0,
        );
        if null > 0 {
            let placed = host(libc::SYS_dup3, null as usize, 0, 0, 0);
            host(libc::SYS_close, null as usize, 0, 0, 0);
            return placed >= 0;
        }
        null == 0
    }
}

/// [`crate::os::dup_clear_of`], by the kernel's calls alone.
unsafe fn clear_of(fd: InheritFd, map: &[(InheritFd, Option<InheritFd>)]) -> InheritFd {
    let mut from: InheritFd = 3;
    loop {
        // SAFETY: copies one descriptor of this child's.
        let at = unsafe {
            host(
                libc::SYS_fcntl,
                fd as usize,
                libc::F_DUPFD_CLOEXEC as usize,
                from as usize,
                0,
            )
        } as InheritFd;
        if at < 0 || !map.iter().any(|&(target, _)| target == at) {
            return at;
        }
        // SAFETY: the copy just made.
        unsafe { host(libc::SYS_close, at as usize, 0, 0, 0) };
        from = at.wrapping_add(1);
    }
}

// --------------------------------------------------------------- signals --

/// Every signal. The kernel's own call is used, because the C library's
/// leaves out the two or three it keeps for itself.
const ALL: u64 = u64::MAX;

/// Set the calling thread's mask; what it was.
unsafe fn set_mask(mask: u64) -> u64 {
    let mut was = 0u64;
    // SAFETY: two sets of the kernel's size, 8 bytes.
    unsafe {
        host(
            libc::SYS_rt_sigprocmask,
            libc::SIG_SETMASK as usize,
            &raw const mask as usize,
            &raw mut was as usize,
            size_of::<u64>(),
        )
    };
    was
}

/// The kernel's record of a disposition (sigaction(2), "C library/kernel
/// differences"), the same on x86-64 and arm64.
#[repr(C)]
struct Disposition {
    handler: usize,
    flags: usize,
    restorer: usize,
    mask: u64,
}

unsafe fn dispose(sig: c_int, to: libc::sighandler_t) {
    let new = Disposition {
        handler: to,
        flags: 0,
        restorer: 0,
        mask: 0,
    };
    // SAFETY: a record of the kernel's shape, for this child's own table.
    unsafe {
        host(
            libc::SYS_rt_sigaction,
            sig as usize,
            &raw const new as usize,
            null::<Disposition>() as usize,
            size_of::<u64>(),
        )
    };
}

/// Every signal this child would answer with a handler is back at its
/// default. An exec does the same, but the mask is lifted before the exec, and
/// a handler that ran then would run in the parent's memory.
unsafe fn forget_handlers() {
    for sig in 1..=64 {
        let mut now = Disposition {
            handler: libc::SIG_DFL,
            flags: 0,
            restorer: 0,
            mask: 0,
        };
        // SAFETY: reads, then changes, this child's own table.
        unsafe {
            host(
                libc::SYS_rt_sigaction,
                sig as usize,
                0,
                &raw mut now as usize,
                size_of::<u64>(),
            );
            if now.handler != libc::SIG_DFL && now.handler != libc::SIG_IGN {
                dispose(sig, libc::SIG_DFL);
            }
        }
    }
}

/// See [`steps`].
#[cfg(test)]
unsafe fn for_the_rows() {
    // SAFETY: this child's own id, and a signal to itself.
    unsafe {
        let sig = steps::SEND.load(Ordering::Relaxed);
        if sig != 0 {
            let me = host(libc::SYS_getpid, 0, 0, 0, 0);
            steps::SENDER.store(me as i32, Ordering::Release);
            host(libc::SYS_kill, me as usize, sig as usize, 0, 0);
        }
    }
    if steps::OVERRUN.load(Ordering::Relaxed) {
        let here = 0u8;
        let page = 4096;
        let mut at = &raw const here as usize & !(page - 1);
        // Down, a page at a time, until the closed page answers with a fault.
        // SAFETY: none of this is sound; the row reads how the child ends.
        unsafe {
            loop {
                (at as *mut u8).write_volatile(1);
                at = at.wrapping_sub(page);
            }
        }
    }
}

/// What the rows ask of the child's steps, and read of its stack. They are
/// this test binary's alone, and the rows that set one run alone in a child.
#[cfg(test)]
pub(crate) mod steps {
    use std::sync::atomic::{AtomicBool, AtomicI32, AtomicUsize};

    /// A signal the child sends itself while it still has this process's
    /// handlers, or 0.
    pub(crate) static SEND: AtomicI32 = AtomicI32::new(0);
    /// The child that sent it.
    pub(crate) static SENDER: AtomicI32 = AtomicI32::new(0);
    /// The child writes just below its stack.
    pub(crate) static OVERRUN: AtomicBool = AtomicBool::new(false);
    /// The most bytes of its stack any child has used.
    pub(crate) static DEEPEST: AtomicUsize = AtomicUsize::new(0);
}
