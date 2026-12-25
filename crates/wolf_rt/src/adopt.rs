//! wolf-lang#847 (wolf-lang#815, `[os.proc.adopt]`; ruling asked,
//! `[os.process.calls.note]` R4, the recommendation implemented): a
//! descriptor this process INHERITED, at 3 or above, made an fs handle —
//! `fs_adopt(fd) -> int ! {invalid, io, unsupported}`.
//!
//! The fs table's handles are its own numbers, never descriptors
//! (`[os.fs.std]`), so a program started with `5>out` could not write to
//! 5 (yew's witness: `fs_write_chunk(5, …)` is `io`). The adoption is
//! `net_adopt_listener`'s (`[os.proc.inherit]`) for any kind of
//! descriptor: the kernel is asked, the handle owns it from then on and
//! `fs_close` closes it, and it is marked close-on-exec, so this process's
//! children get it only through a descriptor map.
//!
//! **What may be adopted** is told by close-on-exec. A descriptor that
//! came across `exec` cannot carry the flag (the exec would have closed
//! it), and every descriptor the runtime makes carries it from birth — the
//! fs and net tables', the signal hub's and the readiness set's, an
//! adopted one's. So the rule is one question to the kernel: open
//! (`F_GETFD` answers) and not close-on-exec. Anything else is `io` —
//! not open, or a descriptor this process already holds (the runtime's
//! own, or one adopted before) — never a trap and never a second owner
//! waiting to close a number twice. 0, 1 and 2 are the standard streams,
//! already handles 0..2, and a number outside 3..=i32::MAX is not a
//! descriptor: `invalid`, before the host is asked. Windows answers
//! `unsupported` after that shape (a handle there is not a small stable
//! number).
//!
//! **One rule for every adoption.** `fs_adopt`, `net_adopt_listener`
//! (`[os.proc.inherit]`) and `net_adopt_stream`
//! (`[os.proc.adopt.stream]`) ask [`Adoption::begin`] and mark with
//! [`Adoption::own`], under one lock: a number one of them took is
//! refused by the other two. Until wolf-lang#1517 the listener call kept
//! a list of its own and never asked, so a program could adopt the
//! listener it had made itself and one descriptor had two owners.

use crate::fs::fs_code;

/// One adoption under way: the lock every adoption holds from its
/// question to its mark, so two of one number cannot both find the flag
/// clear, and the descriptor's flags.
#[cfg(unix)]
pub(crate) struct Adoption {
    raw: std::os::fd::RawFd,
    flags: libc::c_int,
    _held: std::sync::MutexGuard<'static, ()>,
}

#[cfg(unix)]
impl Adoption {
    /// Is `raw` a descriptor this process inherited and nothing here
    /// owns: open, and not close-on-exec? `None` leaves the host's number
    /// in `os_error()` when the host refused (`EBADF`), 0 for one this
    /// process holds.
    pub(crate) fn begin(raw: std::os::fd::RawFd) -> Option<Adoption> {
        static ADOPT: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let held = ADOPT.lock().unwrap_or_else(|p| p.into_inner());
        // SAFETY: F_GETFD reads the descriptor's flags and nothing else.
        let flags = unsafe { libc::fcntl(raw, libc::F_GETFD) };
        if flags < 0 {
            crate::fs::os_error_record(&std::io::Error::last_os_error());
            return None;
        }
        (flags & libc::FD_CLOEXEC == 0).then_some(Adoption {
            raw,
            flags,
            _held: held,
        })
    }

    /// Mark the descriptor close-on-exec and take it. `None` when the
    /// host will not mark it: nothing was taken.
    pub(crate) fn own(self) -> Option<std::os::fd::OwnedFd> {
        use std::os::fd::FromRawFd as _;
        // SAFETY: F_SETFD on a descriptor the kernel said is open.
        if unsafe { libc::fcntl(self.raw, libc::F_SETFD, self.flags | libc::FD_CLOEXEC) } < 0 {
            crate::fs::os_error_record(&std::io::Error::last_os_error());
            return None;
        }
        // SAFETY: an open descriptor no handle and no runtime part holds
        // (it was not close-on-exec until the line above, under the lock);
        // the caller becomes its one owner.
        Some(unsafe { std::os::fd::OwnedFd::from_raw_fd(self.raw) })
    }

    /// Take what descriptor 0 holds under a number of the runtime's own (3
    /// or above, close-on-exec), and leave the null device on 0
    /// (`[os.proc.adopt.stream]`): standard input is at its end from here,
    /// and no child inherits what was there. `None` leaves 0 as it was.
    pub(crate) fn own_off_zero(self) -> Option<std::os::fd::OwnedFd> {
        use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd};
        debug_assert_eq!(self.raw, 0);
        let fresh = |fd: libc::c_int| {
            if fd < 0 {
                crate::fs::os_error_record(&std::io::Error::last_os_error());
                return None;
            }
            // SAFETY: a descriptor the host just made for this call.
            Some(unsafe { OwnedFd::from_raw_fd(fd) })
        };
        // SAFETY: an open of a static path.
        let null =
            fresh(unsafe { libc::open(c"/dev/null".as_ptr(), libc::O_RDWR | libc::O_CLOEXEC) })?;
        // SAFETY: a duplicate of an open descriptor.
        let moved = fresh(unsafe { libc::fcntl(0, libc::F_DUPFD_CLOEXEC, 3) })?;
        // SAFETY: two open descriptors; 0 is replaced in one step, and
        // carries no close-on-exec flag afterwards, as standard input does.
        if unsafe { libc::dup2(null.as_raw_fd(), 0) } < 0 {
            crate::fs::os_error_record(&std::io::Error::last_os_error());
            return None;
        }
        Some(moved)
    }
}

/// `fs_adopt`'s answer: the new handle (3 and up), or the negated code.
pub fn adopt(fd: i64) -> i64 {
    crate::fs::os_error_clear();
    if fd < 3 || fd > i64::from(i32::MAX) {
        return -fs_code::INVALID;
    }
    #[cfg(unix)]
    {
        match Adoption::begin(fd as std::os::fd::RawFd).and_then(Adoption::own) {
            Some(owned) => crate::fs::mint_file(std::fs::File::from(owned)),
            None => -fs_code::IO,
        }
    }
    #[cfg(not(unix))]
    {
        -fs_code::UNSUPPORTED
    }
}

/// `fs_adopt(fd) -> int ! {invalid, io, unsupported}` — the handle, or
/// the negated code (`fs_open`'s shape).
#[unsafe(no_mangle)]
pub extern "C" fn __wolf_rt_fs_adopt(fd: i64) -> i64 {
    adopt(fd)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_shape_is_refused_first() {
        for fd in [i64::MIN, -1, 0, 1, 2, i64::from(i32::MAX) + 1] {
            assert_eq!(adopt(fd), -fs_code::INVALID, "{fd}");
        }
    }

    /// A descriptor made without close-on-exec (as one inherited across
    /// `exec` is) adopts once; the handle writes to it; a second adopt is
    /// `io`; a close-on-exec descriptor (one of this process's own) and a
    /// closed number are `io`.
    #[cfg(unix)]
    #[test]
    fn an_inherited_descriptor_adopts_once() {
        use std::io::{Read as _, Seek as _};
        use std::os::fd::AsRawFd as _;
        let dir = std::env::temp_dir().join(format!("wolf_rt_adopt_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("out");
        let own = std::fs::File::create(&path).unwrap();
        // The runtime's own kind of descriptor: close-on-exec from birth.
        assert_eq!(adopt(i64::from(own.as_raw_fd())), -fs_code::IO);
        // An inherited kind: a duplicate without the flag.
        // SAFETY: dup of a live descriptor.
        let raw = unsafe { libc::dup(own.as_raw_fd()) };
        assert!(raw >= 3);
        let h = adopt(i64::from(raw));
        assert!(h >= 3, "adopted as a handle: {h}");
        // SAFETY: F_GETFD reads flags.
        let flags = unsafe { libc::fcntl(raw, libc::F_GETFD) };
        assert_ne!(flags & libc::FD_CLOEXEC, 0, "close-on-exec once adopted");
        assert_eq!(adopt(i64::from(raw)), -fs_code::IO, "a second adopt");
        crate::fs::with_handle(h, |f| {
            use std::io::Write as _;
            let mut f = f;
            f.write_all(b"R").unwrap();
        })
        .expect("the handle is live");
        let mut back = String::new();
        let mut r = std::fs::File::open(&path).unwrap();
        r.rewind().unwrap();
        r.read_to_string(&mut back).unwrap();
        assert_eq!(back, "R");
        drop(own);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
