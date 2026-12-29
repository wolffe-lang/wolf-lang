//! A child started without a copy of this process (wolf-lang#1578,
//! `[os.proc.fds]`), on linux with glibc.
//!
//! A map of descriptors is placed in one of two ways. The hook
//! (`crate::os`) runs between `fork` and `exec`, says everything a spawn
//! can ask, and costs a fork, whose price grows with this process. The way
//! here gives the C library's `posix_spawn` the map as file actions: since
//! glibc 2.24 it shares this process's memory until the exec and answers a
//! start that failed with the host's number (posix_spawn(3)). It is taken
//! where the child cannot tell the two apart, and [`launch`] says `None`
//! everywhere else, before anything is started, so nothing is started twice.
//!
//! **What the child is given.** Its words and its environment are the
//! hook's own ([`ExecPlan`]). Its signal mask is the calling thread's, and
//! what this process ignores it ignores, as `exec` leaves both; the hook has
//! to put an ignored `SIGPIPE` back only because the standard library resets
//! it. Its program is a path, for `posix_spawnp` does not search `PATH` as
//! the hook does (wolf-lang#1287).

use crate::os::{ChildEnv, ExecPlan, InheritFd, dup_clear_of, ignored_faults};
use std::io::{Error, Result};
use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd};
use std::sync::OnceLock;

/// Start `exe` with `args`, its descriptors set up as `map` says and its
/// environment `env`'s: the child's id, or the host's reason. `None`: this
/// spawn is the hook's, and nothing was started.
pub(crate) fn launch(
    exe: &str,
    args: &[&str],
    map: &[(InheritFd, Option<InheritFd>)],
    env: &ChildEnv<'_>,
) -> Option<Result<libc::pid_t>> {
    // An ignored fault signal is held by the stack guard's handler, which an
    // exec resets: the child must set it ignored itself.
    if !exe.contains('/') || ignored_faults() != [0, 0] || !host_serves() {
        return None;
    }
    let plan = ExecPlan::new(exe, args, env)?;
    // 0 is written whether or not the map names it.
    let named: Vec<InheritFd> = map.iter().map(|&(t, _)| t).chain([0]).collect();
    let mut actions = Actions::new()?;
    // Every source is read before any target is written: one that sits at a
    // number the map names is copied to one it does not, and held until the
    // child has its own.
    let mut moved: Vec<OwnedFd> = Vec::new();
    for &(target, source) in map {
        let Some(mut from) = source else {
            actions.close(target)?;
            continue;
        };
        if named.contains(&from) {
            // SAFETY: a copy of a descriptor the caller holds, owned here.
            from = unsafe { dup_clear_of(from, &named) };
            if from < 0 {
                return None;
            }
            // SAFETY: the copy just made, held by nothing else.
            moved.push(unsafe { OwnedFd::from_raw_fd(from) });
            from = moved.last()?.as_raw_fd();
        }
        actions.dup2(from, target)?;
    }
    if !map.iter().any(|&(t, _)| t == 0) {
        actions.null_on_zero()?;
    }
    let mut pid: libc::pid_t = 0;
    // SAFETY: the plan's strings and pointer arrays and the actions live
    // through the call, which returns once the child runs its program or
    // could not.
    let e = unsafe {
        libc::posix_spawn(
            &mut pid,
            plan.path(),
            &actions.0,
            std::ptr::null(),
            plan.argv(),
            plan.envp(),
        )
    };
    Some(if e == 0 {
        Ok(pid)
    } else {
        Err(Error::from_raw_os_error(e.max(libc::EIO).min(libc::EIO)))
    })
}

/// The file actions of one launch. An action the C library will not record
/// (a target past the descriptor limit) is `None`, and the spawn the hook's,
/// which meets the host with it.
struct Actions(libc::posix_spawn_file_actions_t);

impl Actions {
    fn new() -> Option<Actions> {
        // SAFETY: the call sets the zeroed value up.
        unsafe {
            let mut a: libc::posix_spawn_file_actions_t = std::mem::zeroed();
            (libc::posix_spawn_file_actions_init(&mut a) == 0).then_some(Actions(a))
        }
    }

    fn close(&mut self, fd: InheritFd) -> Option<()> {
        // SAFETY: actions set up by `new`.
        let e = unsafe { libc::posix_spawn_file_actions_addclose(&mut self.0, fd) };
        (e == 0).then_some(())
    }

    fn dup2(&mut self, from: InheritFd, to: InheritFd) -> Option<()> {
        // SAFETY: as `close`.
        let e = unsafe { libc::posix_spawn_file_actions_adddup2(&mut self.0, from, to) };
        (e == 0).then_some(())
    }

    fn null_on_zero(&mut self) -> Option<()> {
        // SAFETY: as `close`; the path is copied (posix_spawn_file_actions_addopen(3)).
        let e = unsafe {
            libc::posix_spawn_file_actions_addopen(
                &mut self.0,
                0,
                c"/dev/null".as_ptr(),
                libc::O_RDWR,
                0,
            )
        };
        (e == 0).then_some(())
    }
}

impl Drop for Actions {
    fn drop(&mut self) {
        // SAFETY: actions set up by `new`, destroyed once.
        unsafe { libc::posix_spawn_file_actions_destroy(&mut self.0) };
    }
}

/// Whether `posix_spawn` starts a child here as `fork` and `exec` do; asked
/// once a process.
///
/// Where the kernel refuses `clone3`, glibc's starts it with the C library's
/// own signals, 32 and 33, ignored (wolf-lang#849), which no released call
/// can undo. It has them right through `CLONE_CLEAR_SIGHAND`, a `clone3` flag
/// since linux 5.5 (clone(2)), on the glibc it was measured on. A `clone3`
/// that is served does not show that it knows the flag, so the versions are
/// asked for too, and any other host keeps the fork.
fn host_serves() -> bool {
    static SERVES: OnceLock<bool> = OnceLock::new();
    *SERVES.get_or_init(|| {
        // SAFETY: a static string; a zeroed record `uname` fills; and a
        // `clone3` of no size, which a kernel that has the call refuses with
        // EINVAL before it reads or makes anything.
        unsafe {
            let libc_is = std::ffi::CStr::from_ptr(libc::gnu_get_libc_version());
            let mut u: libc::utsname = std::mem::zeroed();
            if libc::uname(&mut u) != 0 {
                return false;
            }
            let system = std::ffi::CStr::from_ptr(u.sysname.as_ptr());
            let kernel_is = std::ffi::CStr::from_ptr(u.release.as_ptr());
            at_least(libc_is.to_bytes(), GLIBC_MEASURED)
                && knows_the_flag(system.to_bytes(), kernel_is.to_bytes())
                && libc::syscall(libc::SYS_clone3, 0usize, 0usize) == -1
                && Error::last_os_error().raw_os_error() == Some(libc::EINVAL)
        }
    })
}

const GLIBC_MEASURED: (u32, u32) = (2, 39);
const CLEAR_SIGHAND: (u32, u32) = (5, 5);

/// Whether the kernel's own words say that it has `CLONE_CLEAR_SIGHAND`. 5.5
/// is a number of linux's: another system that runs linux programs counts its
/// releases its own way, so its number says nothing here, however high.
fn knows_the_flag(system: &[u8], release: &[u8]) -> bool {
    system == b"Linux" && at_least(release, CLEAR_SIGHAND)
}

/// Whether a version's text (`2.39`, `6.8.0-155-generic`) is `least` or later;
/// one that does not read as a version is not.
fn at_least(text: &[u8], least: (u32, u32)) -> bool {
    let mut parts = text.split(|b| !b.is_ascii_digit());
    let mut number = || std::str::from_utf8(parts.next()?).ok()?.parse::<u32>().ok();
    match (number(), number()) {
        (Some(major), Some(minor)) => (major, minor) >= least,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_version_is_read_by_its_first_two_numbers() {
        for (text, due) in [
            ("2.39", true),
            ("2.44", true),
            ("3.0", true),
            ("2.38", false),
            ("2.4", false),
            ("2.39.9000", true),
            ("2", false),
            ("", false),
            ("x2.39", false),
        ] {
            assert_eq!(at_least(text.as_bytes(), GLIBC_MEASURED), due, "{text}");
        }
        for (text, due) in [
            ("5.4.0-200-generic", false),
            ("5.5", true),
            ("5.15.0", true),
            ("6.8.0-155-generic", true),
            ("7.2.4", true),
        ] {
            assert_eq!(at_least(text.as_bytes(), CLEAR_SIGHAND), due, "{text}");
        }
    }

    #[test]
    fn a_release_number_is_read_of_linux_alone() {
        for (system, release, due) in [
            ("Linux", "5.5.0", true),
            ("Linux", "5.4.0", false),
            ("PAX", "0.0.1", false),
            ("PAX", "6.0.0", false),
        ] {
            let got = knows_the_flag(system.as_bytes(), release.as_bytes());
            assert_eq!(got, due, "{system} {release}");
        }
    }
}
