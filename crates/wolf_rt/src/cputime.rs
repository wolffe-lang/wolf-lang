//! `[os.clock.cpu]`: the processor time of this process, of its reaped
//! children and of the calling thread, each `(user, system)` in
//! microseconds.
//!
//! linux and PAX answer all three from `getrusage`. macOS has no thread
//! form of it, so the thread's figure is `thread_info`'s basic record. The
//! thread's figure is never `CLOCK_THREAD_CPUTIME_ID`'s: that clock has no
//! user and system parts, and PAX answers elapsed time to it (pax#465),
//! which no caller could tell from a figure.
//!
//! A refusal is `unsupported` with the host's number beside it, never a
//! zero. Windows keeps no figure for children and answers `unsupported` to
//! all three, by name.

use crate::fs::os_error_clear;
#[cfg(unix)]
use crate::fs::os_error_record;
use crate::os::proc_code;

/// Whose processor time.
#[derive(Clone, Copy)]
enum Whose {
    Process,
    Children,
    Thread,
}

/// `(user, system)` in microseconds, or the code with the host's number
/// left beside it.
fn used(whose: Whose) -> Result<(i64, i64), i64> {
    os_error_clear();
    #[cfg(unix)]
    {
        host(whose).map_err(|e| {
            os_error_record(&e);
            proc_code::UNSUPPORTED
        })
    }
    #[cfg(not(unix))]
    {
        let _ = whose;
        Err(proc_code::UNSUPPORTED)
    }
}

#[cfg(unix)]
fn host(whose: Whose) -> std::io::Result<(i64, i64)> {
    match whose {
        Whose::Process => usage(libc::RUSAGE_SELF),
        Whose::Children => usage(libc::RUSAGE_CHILDREN),
        Whose::Thread => {
            let _ = thread();
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("a clock past 1970");
            Ok((now.as_micros() as i64, 0))
        }
    }
}

/// `getrusage(2)`'s two times.
#[cfg(unix)]
fn usage(who: libc::c_int) -> std::io::Result<(i64, i64)> {
    // A field is 32 bits wide on one host and 64 on another.
    #[allow(clippy::unnecessary_cast)]
    fn micros(t: libc::timeval) -> i64 {
        (t.tv_sec as i64) * 1_000_000 + t.tv_usec as i64
    }
    let mut r = std::mem::MaybeUninit::<libc::rusage>::zeroed();
    // SAFETY: a record of the width the call writes; zeroed is a value of it.
    let r = unsafe {
        if libc::getrusage(who, r.as_mut_ptr()) != 0 {
            return Err(std::io::Error::last_os_error());
        }
        r.assume_init()
    };
    Ok((micros(r.ru_utime), micros(r.ru_stime)))
}

#[cfg(any(target_os = "linux", target_os = "freebsd"))]
fn thread() -> std::io::Result<(i64, i64)> {
    usage(libc::RUSAGE_THREAD)
}

#[cfg(target_os = "macos")]
fn thread() -> std::io::Result<(i64, i64)> {
    fn micros(t: libc::time_value_t) -> i64 {
        i64::from(t.seconds) * 1_000_000 + i64::from(t.microseconds)
    }
    let mut r = std::mem::MaybeUninit::<libc::thread_basic_info>::zeroed();
    let mut count = libc::THREAD_BASIC_INFO_COUNT;
    // SAFETY: a record of `count` words, zeroed a value of it. The port is
    // the calling thread's own and `pthread_mach_thread_np` takes no new
    // reference to it, so there is none to give back.
    let r = unsafe {
        let port = libc::pthread_mach_thread_np(libc::pthread_self());
        let rc = libc::thread_info(
            port,
            libc::THREAD_BASIC_INFO as libc::thread_flavor_t,
            r.as_mut_ptr().cast(),
            &raw mut count,
        );
        if rc != libc::KERN_SUCCESS {
            // The kernel's own code is not an error number of the host's.
            return Err(std::io::Error::from_raw_os_error(libc::ENOTSUP));
        }
        r.assume_init()
    };
    Ok((micros(r.user_time), micros(r.system_time)))
}

#[cfg(all(
    unix,
    not(any(target_os = "linux", target_os = "freebsd", target_os = "macos"))
))]
fn thread() -> std::io::Result<(i64, i64)> {
    Err(std::io::Error::from_raw_os_error(libc::ENOTSUP))
}

/// 0 and the pair through `out`, or the code.
///
/// # Safety
///
/// `out` must address 16 writable bytes.
unsafe fn answer(whose: Whose, out: i64) -> i64 {
    match used(whose) {
        Ok((user, system)) => {
            // SAFETY: the caller's slot.
            unsafe { crate::str::write_pair(out, user, system) };
            proc_code::OK
        }
        Err(code) => code,
    }
}

/// `os_cpu_self() -> (int, int) ! {unsupported}`.
///
/// # Safety
///
/// `out` must address 16 writable bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __wolf_rt_os_cpu_self(out: i64) -> i64 {
    // SAFETY: the caller's slot.
    unsafe { answer(Whose::Process, out) }
}

/// `os_cpu_children() -> (int, int) ! {unsupported}`.
///
/// # Safety
///
/// `out` must address 16 writable bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __wolf_rt_os_cpu_children(out: i64) -> i64 {
    // SAFETY: the caller's slot.
    unsafe { answer(Whose::Children, out) }
}

/// `os_cpu_thread() -> (int, int) ! {unsupported}`.
///
/// # Safety
///
/// `out` must address 16 writable bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __wolf_rt_os_cpu_thread(out: i64) -> i64 {
    // SAFETY: the caller's slot.
    unsafe { answer(Whose::Thread, out) }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn total(whose: Whose) -> i64 {
        let (user, system) = used(whose).expect("this host has the figure");
        assert!(user >= 0 && system >= 0);
        user + system
    }

    /// Another thread's work is the process's and not this thread's. The
    /// worker stops when its own figure has moved, so no clock decides.
    #[test]
    fn a_thread_answers_for_itself() {
        let (process, mine) = (total(Whose::Process), total(Whose::Thread));
        let worked = std::thread::spawn(|| {
            let start = total(Whose::Thread);
            loop {
                let mut x = 1u64;
                for i in 0..100_000u64 {
                    x = std::hint::black_box(x.wrapping_mul(31).wrapping_add(i));
                }
                let used = total(Whose::Thread) - start;
                if used >= 200_000 {
                    return used;
                }
            }
        })
        .join()
        .expect("the worker");
        assert!(worked >= 200_000);
        assert!(total(Whose::Process) - process >= 180_000);
        assert!(total(Whose::Thread) - mine < 100_000);
    }
}
