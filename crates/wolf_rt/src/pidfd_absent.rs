//! wolf-lang#1243: the runtime defines `pidfd_spawnp` and `pidfd_getpid`
//! itself, hidden, as functions that answer as an absent call does. A
//! program that spawns then imports neither from glibc, and needs no
//! `GLIBC_2.39`, so a build on glibc 2.39 starts on older glibc.
//!
//! **Why the program needs them.** The runtime spawns through the Rust
//! standard library's `Command`. Its glibc `posix_spawn` path declares both
//! functions with `weak!`, which on ELF is `#[linkage = "extern_weak"]`
//! (Rust 1.97.1: `library/std/src/sys/process/unix/unix.rs`, the
//! `pidfd_spawnp` declaration near line 475;
//! `library/std/src/sys/pal/unix/linux/pidfd.rs`, `PidFd::pid`, lines
//! 26–49). A link on a 2.39 host finds both in `libc.so.6` and imports them
//! at `GLIBC_2.39`, a version need the loader enforces, so the program
//! would not start on any older glibc. Defined here, both references bind to
//! these definitions: nothing is imported, and nothing is exported, because
//! they are hidden.
//!
//! **What std does with them.** std reads either pointer only under the
//! unstable `CommandExt::create_pidfd`, which the runtime never sets, so no
//! wolf program calls either function. If a pidfd were asked for, std 1.97.1
//! would do this:
//! - **Probe** (`unix.rs` 494–527). `pidfd_open` succeeds, so the probe
//!   records the fork path. It then tests
//!   `pidfd_spawnp.get().is_some() && let Ok(pid) = pidfd.pid()`.
//! - **Kernel before 6.13.** `PidFd::pid`'s `PIDFD_GET_INFO` ioctl fails with
//!   `EINVAL` or `ENOTTY`, so it calls `pidfd_getpid`. That answers
//!   `ENOSYS`, the probe stays on the fork path, and std spawns by fork and
//!   exec, with a pidfd from `clone3`.
//! - **Kernel 6.13 or later.** The ioctl answers, so the probe records
//!   `SPAWN`. The call at `unix.rs` 771–787 gets `ENOSYS` from
//!   `pidfd_spawnp`, records the fork path, and returns `Ok(None)`. That is
//!   the same fork-and-exec spawn.
//!
//! The probe's result is kept for the process. So the cost is at most one
//! extra call per process, after which std behaves exactly as it does with
//! a null pointer, as on glibc 2.39 under a kernel without `clone3`.
//!
//! **Why functions and not null.** Under GNU ld, an absolute zero reached
//! through the GOT in a PIE (the form std's object uses,
//! `R_X86_64_GOTPCREL`) comes out as the load address or is refused,
//! however it is defined. Hidden functions are ordinary definitions under
//! every linker.
//!
//! **How they reach a program.** The two functions and an anchor share one
//! section, written entirely in assembly. `pidfd_getpid` sets `errno`
//! itself through libc's `__errno_location`, so the section refers to
//! nothing else in the program. The spawn code refers to the anchor
//! ([`keep`]), so a program that spawns carries them. Weak references alone
//! would not pull them out of the archive.
//!
//! **What a program that never spawns keeps.** lld's `--gc-sections` drops
//! the section. GNU ld keeps it: it roots a hidden definition of a name that
//! a linked shared library also defines, here `libc.so.6`, even when nothing
//! refers to it. So under GNU ld such a program carries this one section
//! (26 bytes on x86-64), hidden, and unreachable, since std's code that
//! would call it is collected. The row `no_spawn_reaches_neither` holds it
//! to 64 bytes.
//!
//! **What else changes.** A C library linked statically into a wolf program
//! that calls either function gets the `ENOSYS` answer, where it used to get
//! glibc's function. Shared libraries are unaffected.
//!
//! **Where this applies.** Linux gnu on x86-64 and aarch64 only. macOS links
//! Mach-O, Windows links COFF, musl has neither function, and wasm and
//! freestanding targets spawn nothing. Any other linux-gnu architecture
//! links as before.
//!
//! **What would show std changed.** The rows in
//! `crates/wolf_driver/tests/spawn_glibc_floor.rs` cover it:
//! `std_pidfd_references_are_known` fails when a toolchain moves or adds a
//! reference, and `spawn_asks_for_no_pidfd` traces a real spawn.

#[cfg(all(target_os = "linux", target_env = "gnu", target_arch = "x86_64"))]
core::arch::global_asm!(
    ".pushsection .text.wolf_rt_pidfd_absent,\"ax\",@progbits",
    ".globl pidfd_spawnp",
    ".hidden pidfd_spawnp",
    ".type pidfd_spawnp,@function",
    "pidfd_spawnp:",
    "mov ${enosys}, %eax",
    "ret",
    ".size pidfd_spawnp, .-pidfd_spawnp",
    ".globl pidfd_getpid",
    ".hidden pidfd_getpid",
    ".type pidfd_getpid,@function",
    "pidfd_getpid:",
    "push %rax",
    "call __errno_location@PLT",
    "movl ${enosys}, (%rax)",
    "pop %rcx",
    "mov $-1, %eax",
    "ret",
    ".size pidfd_getpid, .-pidfd_getpid",
    ".globl __wolf_rt_pidfd_absent_anchor",
    ".hidden __wolf_rt_pidfd_absent_anchor",
    ".type __wolf_rt_pidfd_absent_anchor,@function",
    "__wolf_rt_pidfd_absent_anchor:",
    "ret",
    ".size __wolf_rt_pidfd_absent_anchor, .-__wolf_rt_pidfd_absent_anchor",
    ".popsection",
    enosys = const libc::ENOSYS,
    options(att_syntax),
);

#[cfg(all(target_os = "linux", target_env = "gnu", target_arch = "aarch64"))]
core::arch::global_asm!(
    ".pushsection .text.wolf_rt_pidfd_absent,\"ax\",@progbits",
    ".globl pidfd_spawnp",
    ".hidden pidfd_spawnp",
    ".type pidfd_spawnp,@function",
    "pidfd_spawnp:",
    "mov w0, #{enosys}",
    "ret",
    ".size pidfd_spawnp, .-pidfd_spawnp",
    ".globl pidfd_getpid",
    ".hidden pidfd_getpid",
    ".type pidfd_getpid,@function",
    "pidfd_getpid:",
    "stp x29, x30, [sp, #-16]!",
    "mov x29, sp",
    "bl __errno_location",
    "mov w1, #{enosys}",
    "str w1, [x0]",
    "mov w0, #-1",
    "ldp x29, x30, [sp], #16",
    "ret",
    ".size pidfd_getpid, .-pidfd_getpid",
    ".globl __wolf_rt_pidfd_absent_anchor",
    ".hidden __wolf_rt_pidfd_absent_anchor",
    ".type __wolf_rt_pidfd_absent_anchor,@function",
    "__wolf_rt_pidfd_absent_anchor:",
    "ret",
    ".size __wolf_rt_pidfd_absent_anchor, .-__wolf_rt_pidfd_absent_anchor",
    ".popsection",
    enosys = const libc::ENOSYS,
);

/// Keeps the two definitions in every program that spawns, by referring to
/// their anchor, which sits in the same section. Every spawn through std's
/// `Command` calls this first. Where the definitions do not apply, it does
/// nothing.
#[inline(always)]
pub(crate) fn keep() {
    #[cfg(all(
        target_os = "linux",
        target_env = "gnu",
        any(target_arch = "x86_64", target_arch = "aarch64")
    ))]
    {
        unsafe extern "C" {
            fn __wolf_rt_pidfd_absent_anchor();
        }
        let _ = core::hint::black_box(__wolf_rt_pidfd_absent_anchor as unsafe extern "C" fn());
    }
}

#[cfg(all(
    test,
    target_os = "linux",
    target_env = "gnu",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
mod tests {
    unsafe extern "C" {
        #[link_name = "pidfd_spawnp"]
        fn absent_spawnp(
            pidfd: *mut libc::c_int,
            path: *const libc::c_char,
            file_actions: *const libc::posix_spawn_file_actions_t,
            attrp: *const libc::posix_spawnattr_t,
            argv: *const *mut libc::c_char,
            envp: *const *mut libc::c_char,
        ) -> libc::c_int;
        #[link_name = "pidfd_getpid"]
        fn absent_getpid(pidfd: libc::c_int) -> libc::pid_t;
    }

    /// Both definitions answer `ENOSYS` and touch nothing. glibc's own
    /// `pidfd_getpid(-1)` answers `EBADF`, so the `ENOSYS` here also shows
    /// the call reached these definitions and not libc's.
    #[test]
    fn pidfd_absent_answers_enosys() {
        let mut fd: libc::c_int = -1;
        let argv: [*mut libc::c_char; 1] = [std::ptr::null_mut()];
        let envp: [*mut libc::c_char; 1] = [std::ptr::null_mut()];
        // SAFETY: the definition reads none of its arguments.
        let r = unsafe {
            absent_spawnp(
                &mut fd,
                c"/nonexistent".as_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                argv.as_ptr(),
                envp.as_ptr(),
            )
        };
        assert_eq!((r, fd), (libc::ENOSYS, -1));
        // SAFETY: the calling thread's own errno slot.
        unsafe { *libc::__errno_location() = 0 };
        // SAFETY: the definition reads nothing and sets errno.
        let pid = unsafe { absent_getpid(-1) };
        // SAFETY: as above.
        let errno = unsafe { *libc::__errno_location() };
        assert_eq!((pid, errno), (-1, libc::ENOSYS));
    }
}
