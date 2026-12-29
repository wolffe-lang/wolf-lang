//! Budgeted inventory adapters and byte-component calls. Directory records
//! come from the shared fixed-buffer stream backend, never a libc DIR stream.
//! A prechecked special file is refused before open; a replacement racing the
//! check may still be opened, but no mismatched descriptor is returned/read.

#[cfg(unix)]
use crate::fs::os_error_record;
use crate::fs::{fs_code, os_error_clear};
#[cfg(unix)]
use crate::str::write_word;

pub mod limits {
    pub const LIVE_CURSORS: usize = 64;
    pub const COMPONENT_MAX: usize = 255;
    pub const LINK_MAX: i64 = 65536;
    pub const UNOBSERVED: u8 = 255;
}
pub mod code {
    pub const BUDGET: i64 = 12;
    pub const CHANGED: i64 = 13;
}

pub(crate) fn component_ok(name: &[u8]) -> bool {
    !name.is_empty()
        && name.len() <= limits::COMPONENT_MAX
        && name != b"."
        && name != b".."
        && !name.contains(&b'/')
        && !name.contains(&0)
}
pub(crate) fn component_open_word(open: i64) -> Option<(bool, bool)> {
    use crate::fs::fs_mode as m;
    let directory = open & m::DIRECTORY != 0;
    match open & !(m::NOFOLLOW | m::DIRECTORY) {
        m::READ => Some((false, directory)),
        m::READ_NONBLOCK => Some((true, directory)),
        _ => None,
    }
}
#[cfg(unix)]
unsafe fn component_of(hdr: i64) -> Result<std::ffi::CString, i64> {
    let Some(bytes) = (unsafe { crate::list::u8_elems(hdr) }) else {
        return Err(fs_code::INVALID);
    };
    if !component_ok(bytes) {
        return Err(fs_code::INVALID);
    }
    std::ffi::CString::new(bytes).map_err(|_| fs_code::INVALID)
}
#[cfg(not(unix))]
unsafe fn component_shape(hdr: i64) -> Result<(), i64> {
    match unsafe { crate::list::u8_elems(hdr) } {
        Some(b) if component_ok(b) => Ok(()),
        _ => Err(fs_code::INVALID),
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
type Cursor = std::sync::Arc<std::sync::Mutex<Option<crate::fs_stream_host::Inventory>>>;
#[cfg(any(target_os = "linux", target_os = "macos"))]
struct Cursors {
    next: i64,
    reserved: usize,
    live: Vec<(i64, Cursor)>,
}
#[cfg(any(target_os = "linux", target_os = "macos"))]
static CURSORS: std::sync::Mutex<Cursors> = std::sync::Mutex::new(Cursors {
    next: 1,
    reserved: 0,
    live: Vec::new(),
});
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn cursors() -> std::sync::MutexGuard<'static, Cursors> {
    CURSORS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn cursor_of(id: i64) -> Option<Cursor> {
    cursors()
        .live
        .iter()
        .find(|(n, _)| *n == id)
        .map(|(_, c)| std::sync::Arc::clone(c))
}
#[cfg(any(target_os = "linux", target_os = "macos"))]
struct Reservation(bool);
#[cfg(any(target_os = "linux", target_os = "macos"))]
impl Drop for Reservation {
    fn drop(&mut self) {
        if self.0 {
            cursors().reserved -= 1;
        }
    }
}
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn host_failure(e: crate::fs_stream_host::Failure) -> i64 {
    crate::fs::os_error_set(i64::from(e.errno));
    match e.tag {
        "budget" => code::BUDGET,
        "invalid" => fs_code::INVALID,
        "denied" => fs_code::DENIED,
        "not_found" => fs_code::NOT_FOUND,
        "unsupported" => fs_code::UNSUPPORTED,
        _ => fs_code::IO,
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn __wolf_rt_fs_dir_cursor_open(
    dir: i64,
    max_entries: i64,
    max_bytes: i64,
    max_name: i64,
    max_scan: i64,
) -> i64 {
    os_error_clear();
    let bounds = [max_entries, max_bytes, max_name, max_scan];
    if bounds.iter().any(|&n| n < 0) {
        return -fs_code::INVALID;
    }
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        use std::os::fd::AsRawFd;
        let id = {
            let mut t = cursors();
            if t.live.len() + t.reserved >= limits::LIVE_CURSORS {
                return -code::BUDGET;
            }
            let Some(next) = t.next.checked_add(1) else {
                return -fs_code::IO;
            };
            let additional = limits::LIVE_CURSORS - t.live.len();
            if t.live.try_reserve_exact(additional).is_err() {
                return -fs_code::IO;
            }
            let id = t.next;
            t.next = next;
            t.reserved += 1;
            id
        };
        let mut reservation = Reservation(true);
        let Some(parent) = crate::fs::with_handle(dir, |f| f.try_clone()) else {
            return -fs_code::IO;
        };
        let parent = match parent {
            Ok(f) => f,
            Err(e) => return -crate::fs::code_of(&e),
        };
        let d = match crate::fs_stream_host::Directory::open_at(parent.as_raw_fd()) {
            Ok(d) => d,
            Err(e) => return -host_failure(e),
        };
        let c = std::sync::Arc::new(std::sync::Mutex::new(Some(d.into_inventory(bounds))));
        let mut t = cursors();
        t.reserved -= 1;
        reservation.0 = false;
        t.live.push((id, c));
        id
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = dir;
        -fs_code::UNSUPPORTED
    }
}

/// # Safety
/// out addresses one writable word.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __wolf_rt_fs_dir_cursor_next(id: i64, out: i64) -> i64 {
    os_error_clear();
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        use std::os::fd::AsRawFd;
        let Some(shared) = cursor_of(id) else {
            return fs_code::IO;
        };
        let mut guard = shared
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(c) = guard.as_mut() else {
            return fs_code::IO;
        };
        let fd = c.file().as_raw_fd();
        let name = match c.next_name() {
            Ok(Some(n)) => n,
            Ok(None) => return fs_code::EOF,
            Err(e) => return host_failure(e),
        };
        let c_name = match std::ffi::CString::new(name.as_slice()) {
            Ok(c) => c,
            Err(_) => return fs_code::IO,
        };
        let kind = crate::fs_at::stat_words(fd, &c_name, false)
            .map_or(limits::UNOBSERVED, |w| w.identity().0 as u8);
        let (hdr, data) = crate::list::new_list_len(1, name.len() + 1);
        // SAFETY: the newly allocated list has exactly name.len()+1 bytes.
        unsafe {
            *data = kind;
            core::ptr::copy_nonoverlapping(name.as_ptr(), data.add(1), name.len());
            write_word(out, hdr as i64);
        }
        fs_code::OK
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = (id, out);
        fs_code::IO
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn __wolf_rt_fs_dir_cursor_close(id: i64) -> i64 {
    os_error_clear();
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        let shared = {
            let mut t = cursors();
            let Some(i) = t.live.iter().position(|(n, _)| *n == id) else {
                return fs_code::IO;
            };
            t.live.swap_remove(i).1
        };
        let mut guard = shared
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(c) = guard.take() else {
            return fs_code::IO;
        };
        match c.close() {
            Ok(()) => fs_code::OK,
            Err(e) => {
                crate::fs::os_error_set(i64::from(e.errno));
                fs_code::IO
            }
        }
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = id;
        fs_code::IO
    }
}

// ------------------------------------------------------- one component --

/// `fs_lstat_component(dir, name) -> List[int] ! {denied, invalid, io,
/// not_found, unsupported}` (`[os.fs.component.lstat]`) — `[os.fs.stat]`'s
/// twenty-word record of ONE component at the held directory, never
/// following a final link (`fs_lstat_at`'s call, the name as bytes).
///
/// # Safety
///
/// `name` must be a live `List[byte]` header; `out` must address 8
/// writable bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __wolf_rt_fs_lstat_component(dir: i64, name: i64, out: i64) -> i64 {
    os_error_clear();
    #[cfg(unix)]
    {
        use std::os::fd::AsRawFd as _;
        let c = match unsafe { component_of(name) } {
            Ok(c) => c,
            Err(code) => return code,
        };
        let Some(r) =
            crate::fs::with_handle(dir, |f| crate::fs_at::stat_words(f.as_raw_fd(), &c, false))
        else {
            return fs_code::IO;
        };
        let w = match r {
            Err(e) => return crate::fs_at::at_code(&e),
            Ok(w) => w,
        };
        let Some(rec) = crate::fs_at::record_of(&w) else {
            return fs_code::IO;
        };
        let hdr = crate::list::new_list(8);
        for v in rec {
            crate::list::push_int(hdr, v);
        }
        unsafe { write_word(out, hdr as i64) };
        fs_code::OK
    }
    #[cfg(not(unix))]
    {
        let _ = (dir, out);
        if let Err(code) = unsafe { component_shape(name) } {
            return code;
        }
        fs_code::UNSUPPORTED
    }
}

/// The no-follow kind and identity of `name` at `dirfd`.
#[cfg(unix)]
fn identity_at(dirfd: libc::c_int, name: &std::ffi::CStr) -> std::io::Result<(i64, i64, i64)> {
    crate::fs_at::stat_words(dirfd, name, false).map(|w| w.identity())
}

/// The kind and identity of an open descriptor (`fstat`).
#[cfg(unix)]
fn identity_fd(fd: libc::c_int) -> std::io::Result<(i64, i64, i64)> {
    // SAFETY: `stat` is plain integers; all-zero is a valid value.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: a live descriptor and a writable stat.
    if unsafe { libc::fstat(fd, &mut st) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok((
        crate::fs_at::kind_of_mode(st.st_mode),
        st.st_dev as i64,
        st.st_ino as i64,
    ))
}

/// `fs_open_component(dir, name, open, dev, ino) -> int ! {changed,
/// denied, invalid, io, not_found, unsupported}`
/// (`[os.fs.component.open]`) — ONE component at the held directory,
/// opened for reading only if it is a file or a directory whose device
/// and inode are `dev` and `ino`: the handle (>= 3), or `-code`. The open
/// word is a read (0) or a non-blocking read (5) with the no-follow bit
/// (16, implied) and the directory bit (32); anything else is `invalid`.
/// A prechecked link, fifo, socket or device is `invalid` before open; a
/// raced replacement can have open side effects. A different identity is
/// `changed` before the open, and so is one after
/// it (the descriptor is closed, nothing read). The open itself is
/// non-blocking; a read word's handle is made blocking once it is held.
///
/// # Safety
///
/// `name` must be a live `List[byte]` header.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __wolf_rt_fs_open_component(
    dir: i64,
    name: i64,
    open: i64,
    dev: i64,
    ino: i64,
) -> i64 {
    os_error_clear();
    let Some((nonblocking, directory)) = component_open_word(open) else {
        return -fs_code::INVALID;
    };
    #[cfg(unix)]
    {
        use crate::fs::stat_kind;
        use std::os::fd::{AsRawFd as _, FromRawFd as _};
        let c = match unsafe { component_of(name) } {
            Ok(c) => c,
            Err(code) => return -code,
        };
        // The lookup and the open under the table's lock: neither parks (the
        // open is non-blocking, and only a file or a directory is opened).
        let Some(r) = crate::fs::with_handle(dir, |f| -> Result<libc::c_int, i64> {
            let d = f.as_raw_fd();
            let (kind, d0, i0) = identity_at(d, &c).map_err(|e| crate::fs_at::at_code(&e))?;
            if kind != stat_kind::FILE && kind != stat_kind::DIR {
                return Err(fs_code::INVALID);
            }
            if directory && kind != stat_kind::DIR {
                return Err(fs_code::INVALID);
            }
            if (d0, i0) != (dev, ino) {
                return Err(code::CHANGED);
            }
            let mut flags = libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC;
            if directory {
                flags |= libc::O_DIRECTORY;
            }
            // SAFETY: a live descriptor and a NUL-terminated name.
            let raw = unsafe { libc::openat(d, c.as_ptr(), flags) };
            if raw < 0 {
                let e = std::io::Error::last_os_error();
                // The name was a file or a directory a moment ago: a link or
                // a non-directory found now is a change.
                if matches!(e.raw_os_error(), Some(libc::ELOOP | libc::ENOTDIR)) {
                    os_error_record(&e);
                    return Err(code::CHANGED);
                }
                return Err(crate::fs::code_of(&e));
            }
            Ok(raw)
        }) else {
            return -fs_code::IO;
        };
        let raw = match r {
            Err(code) => return -code,
            Ok(raw) => raw,
        };
        // SAFETY: the descriptor the host just answered, owned from here
        // (closed by the drop on every refusal below).
        let file = unsafe { std::fs::File::from_raw_fd(raw) };
        match identity_fd(raw) {
            Err(e) => return -crate::fs::code_of(&e),
            Ok((kind, d1, i1)) => {
                if (d1, i1) != (dev, ino) || (kind != stat_kind::FILE && kind != stat_kind::DIR) {
                    return -code::CHANGED;
                }
            }
        }
        if !nonblocking {
            // SAFETY: a live descriptor; F_GETFL/F_SETFL take and return ints.
            let fl = unsafe { libc::fcntl(raw, libc::F_GETFL) };
            if fl < 0 || unsafe { libc::fcntl(raw, libc::F_SETFL, fl & !libc::O_NONBLOCK) } < 0 {
                return -crate::fs::code_of(&std::io::Error::last_os_error());
            }
        }
        crate::fs::mint_file(file)
    }
    #[cfg(not(unix))]
    {
        let _ = (dir, dev, ino, nonblocking, directory);
        if let Err(code) = unsafe { component_shape(name) } {
            return -code;
        }
        -fs_code::UNSUPPORTED
    }
}

/// `fs_read_link_component(dir, name, max, dev, ino) -> List[byte] !
/// {budget, changed, denied, invalid, io, not_found, unsupported}`
/// (`[os.fs.component.readlink]`) — the target of the link ONE component
/// names at the held directory, its bytes as stored, read into `max + 1`
/// bytes: a target of `max` bytes or fewer is answered whole, a longer
/// one is `budget`. `max` outside `0..=LINK_MAX` is `invalid`; a name that
/// is no link `invalid`; a link whose device and inode are not `dev` and
/// `ino`, before or after the read, `changed`.
///
/// # Safety
///
/// `name` must be a live `List[byte]` header; `out` must address 8
/// writable bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __wolf_rt_fs_read_link_component(
    dir: i64,
    name: i64,
    max: i64,
    dev: i64,
    ino: i64,
    out: i64,
) -> i64 {
    os_error_clear();
    if !(0..=limits::LINK_MAX).contains(&max) {
        return fs_code::INVALID;
    }
    #[cfg(unix)]
    {
        use crate::fs::stat_kind;
        use std::os::fd::AsRawFd as _;
        let c = match unsafe { component_of(name) } {
            Ok(c) => c,
            Err(code) => return code,
        };
        let Some(r) = crate::fs::with_handle(dir, |f| -> Result<Vec<u8>, i64> {
            let d = f.as_raw_fd();
            let (kind, d0, i0) = identity_at(d, &c).map_err(|e| crate::fs_at::at_code(&e))?;
            if kind != stat_kind::LINK {
                return Err(fs_code::INVALID);
            }
            if (d0, i0) != (dev, ino) {
                return Err(code::CHANGED);
            }
            let cap = max as usize + 1;
            let mut buf = vec![0u8; cap];
            // SAFETY: a live descriptor, a NUL-terminated name and `cap`
            // writable bytes.
            let n = unsafe { libc::readlinkat(d, c.as_ptr(), buf.as_mut_ptr().cast(), cap) };
            if n < 0 {
                let e = std::io::Error::last_os_error();
                // A link a moment ago: no link now is a change.
                if e.raw_os_error() == Some(libc::EINVAL) {
                    os_error_record(&e);
                    return Err(code::CHANGED);
                }
                return Err(crate::fs::code_of(&e));
            }
            match identity_at(d, &c) {
                Ok((k1, d1, i1)) if k1 == stat_kind::LINK && (d1, i1) == (dev, ino) => {}
                Ok(_) => return Err(code::CHANGED),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    os_error_record(&e);
                    return Err(code::CHANGED);
                }
                Err(e) => return Err(crate::fs_at::at_code(&e)),
            }
            let n = n as usize;
            if n > max as usize {
                return Err(code::BUDGET);
            }
            buf.truncate(n);
            Ok(buf)
        }) else {
            return fs_code::IO;
        };
        match r {
            Err(code) => code,
            Ok(target) => {
                unsafe { crate::fs::write_bytes_list(out, &target) };
                fs_code::OK
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = (dir, dev, ino, out);
        if let Err(code) = unsafe { component_shape(name) } {
            return code;
        }
        fs_code::UNSUPPORTED
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::fs::{__wolf_rt_fs_close, fs_mode};

    fn scratch(name: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("wolf-rt-cursor-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn hold(p: &std::path::Path) -> i64 {
        let s = p.display().to_string();
        // SAFETY: a str pair this test owns.
        let fd = unsafe {
            crate::fs::__wolf_rt_fs_open(
                s.as_ptr() as i64,
                s.len() as i64,
                fs_mode::DIRECTORY | fs_mode::NOFOLLOW,
            )
        };
        assert!(fd >= 3, "a directory opens under both bits: {fd}");
        fd
    }

    fn next(c: i64) -> Result<Vec<u8>, i64> {
        let mut out = [0i64; 1];
        // SAFETY: an 8-byte slot this test owns.
        let rc = unsafe { __wolf_rt_fs_dir_cursor_next(c, out.as_mut_ptr() as i64) };
        if rc != fs_code::OK {
            return Err(rc);
        }
        // SAFETY: the shim minted a List[byte] header.
        Ok(unsafe { crate::list::u8_elems(out[0]) }.unwrap().to_vec())
    }

    fn bytes(b: &[u8]) -> i64 {
        crate::list::from_bytes(b) as i64
    }

    /// The component's shape, on every host: one name, no more.
    #[test]
    fn a_component_is_one_name() {
        let ok: [&[u8]; 5] = [b"a", b"...", b"a b", &[255], &[b'x'; 255]];
        for name in ok {
            assert!(component_ok(name), "{name:?}");
        }
        let bad: [&[u8]; 7] = [b"", b".", b"..", b"a/b", b"/", b"a\0", &[b'x'; 256]];
        for name in bad {
            assert!(!component_ok(name), "{name:?}");
        }
        assert_eq!(component_open_word(0), Some((false, false)));
        assert_eq!(component_open_word(48), Some((false, true)));
        assert_eq!(component_open_word(21), Some((true, false)));
        for bad in [1, 2, 3, 4, 6, 64, -1] {
            assert_eq!(component_open_word(bad), None, "{bad}");
        }
    }

    /// Each limit admits exactly its value and refuses one past it before
    /// the name is copied; the scan limit is sticky; `eof` only at the end.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn the_limits_admit_at_and_refuse_one_past() {
        let d = scratch("limits");
        std::fs::write(d.join("a"), b"x").unwrap();
        std::fs::write(d.join("bb"), b"y").unwrap();
        let h = hold(&d);
        let c = __wolf_rt_fs_dir_cursor_open(h, 2, 3, 2, 8);
        assert!(c >= 1, "{c}");
        let mut got = vec![next(c).unwrap(), next(c).unwrap()];
        got.sort();
        assert_eq!(got, vec![b"\0a".to_vec(), b"\0bb".to_vec()]);
        assert_eq!(next(c), Err(fs_code::EOF));
        assert_eq!(next(c), Err(fs_code::EOF));
        assert_eq!(__wolf_rt_fs_dir_cursor_close(c), fs_code::OK);
        // Two bytes in all: "a" fits, "bb" would make three.
        let c = __wolf_rt_fs_dir_cursor_open(h, 2, 2, 2, 8);
        let mut seen = Vec::new();
        for _ in 0..3 {
            seen.push(next(c));
        }
        assert!(seen.contains(&Ok(b"\0a".to_vec())) || seen.contains(&Ok(b"\0bb".to_vec())));
        assert!(seen.contains(&Err(code::BUDGET)), "{seen:?}");
        assert_eq!(next(c), Err(fs_code::EOF));
        assert_eq!(__wolf_rt_fs_dir_cursor_close(c), fs_code::OK);
        let c = __wolf_rt_fs_dir_cursor_open(h, 2, 3, 2, 0);
        assert_eq!(next(c), Err(code::BUDGET));
        assert_eq!(next(c), Err(code::BUDGET));
        assert_eq!(__wolf_rt_fs_dir_cursor_close(c), fs_code::OK);
        assert_eq!(__wolf_rt_fs_dir_cursor_close(c), fs_code::IO);
        assert_eq!(next(c), Err(fs_code::IO));
        assert_eq!(
            __wolf_rt_fs_dir_cursor_open(h, -1, 0, 0, 0),
            -fs_code::INVALID
        );
        assert_eq!(
            __wolf_rt_fs_dir_cursor_open(1_000_000, 1, 1, 1, 1),
            -fs_code::IO
        );
        let _ = __wolf_rt_fs_close(h);
        let _ = std::fs::remove_dir_all(&d);
    }

    /// The record, the open and the link read of one component, through a
    /// handle whose path was moved; identity held; shapes refused first.
    #[test]
    fn one_component_by_identity() {
        use std::os::unix::fs::MetadataExt as _;
        let d = scratch("component");
        std::fs::create_dir(d.join("in")).unwrap();
        std::fs::write(d.join("in/f"), b"wolves").unwrap();
        std::os::unix::fs::symlink("abcd", d.join("in/l")).unwrap();
        let h = hold(&d.join("in"));
        std::fs::rename(d.join("in"), d.join("moved")).unwrap();
        let fm = std::fs::symlink_metadata(d.join("moved/f")).unwrap();
        let lm = std::fs::symlink_metadata(d.join("moved/l")).unwrap();
        let (fdev, fino) = (fm.dev() as i64, fm.ino() as i64);
        let (ldev, lino) = (lm.dev() as i64, lm.ino() as i64);
        let mut out = [0i64; 1];
        let slot = out.as_mut_ptr() as i64;
        unsafe {
            assert_eq!(
                __wolf_rt_fs_lstat_component(h, bytes(b"f"), slot),
                fs_code::OK
            );
            let rec = crate::list::i64_elems(out[0]).unwrap().to_vec();
            assert_eq!(
                rec,
                crate::fs::path_record(&d.join("moved/f").display().to_string(), false)
                    .unwrap()
                    .unwrap(),
                "the path's record"
            );
            assert_eq!(
                __wolf_rt_fs_lstat_component(h, bytes(b".."), slot),
                fs_code::INVALID
            );
            assert_eq!(
                __wolf_rt_fs_lstat_component(h, bytes(b"x/f"), slot),
                fs_code::INVALID
            );
            assert_eq!(
                __wolf_rt_fs_lstat_component(h, bytes(b"zz"), slot),
                fs_code::NOT_FOUND
            );
            let fd = __wolf_rt_fs_open_component(h, bytes(b"f"), 0, fdev, fino);
            assert!(fd >= 3, "{fd}");
            let _ = __wolf_rt_fs_close(fd);
            assert_eq!(
                __wolf_rt_fs_open_component(h, bytes(b"f"), 0, fdev, fino + 1),
                -code::CHANGED
            );
            assert_eq!(
                __wolf_rt_fs_open_component(h, bytes(b"l"), 0, ldev, lino),
                -fs_code::INVALID
            );
            assert_eq!(
                __wolf_rt_fs_open_component(h, bytes(b"f"), 1, fdev, fino),
                -fs_code::INVALID
            );
            assert_eq!(
                __wolf_rt_fs_read_link_component(h, bytes(b"l"), 4, ldev, lino, slot),
                fs_code::OK
            );
            assert_eq!(crate::list::u8_elems(out[0]).unwrap(), b"abcd");
            assert_eq!(
                __wolf_rt_fs_read_link_component(h, bytes(b"l"), 3, ldev, lino, slot),
                code::BUDGET
            );
            assert_eq!(
                __wolf_rt_fs_read_link_component(h, bytes(b"l"), 4, ldev, lino + 1, slot),
                code::CHANGED
            );
            assert_eq!(
                __wolf_rt_fs_read_link_component(h, bytes(b"f"), 4, fdev, fino, slot),
                fs_code::INVALID
            );
            assert_eq!(
                __wolf_rt_fs_read_link_component(
                    h,
                    bytes(b"l"),
                    limits::LINK_MAX + 1,
                    ldev,
                    lino,
                    slot
                ),
                fs_code::INVALID
            );
        }
        let _ = __wolf_rt_fs_close(h);
        let _ = std::fs::remove_dir_all(&d);
    }
}
