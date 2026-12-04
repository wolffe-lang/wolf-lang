//! Bounded directory records and exact descriptor operations. No language
//! handle table lives here. The checked machine has its own adapter and state;
//! this module never owns language regions or accumulates returned entries.

use std::fs::File;

pub(crate) const SUPPORTED: bool = cfg!(any(target_os = "linux", target_os = "macos"));
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) const BUFFER_BYTES: usize = 4096;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Failure {
    pub tag: &'static str,
    pub errno: i32,
}
impl Failure {
    pub(crate) const fn new(tag: &'static str) -> Self {
        Self { tag, errno: 0 }
    }
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(crate) fn host(e: std::io::Error) -> Self {
        let errno = e.raw_os_error().unwrap_or(0);
        if errno == libc::ENOTSUP || errno == libc::EOPNOTSUPP {
            return Self {
                tag: "unsupported",
                errno,
            };
        }
        let tag = match errno {
            libc::ENOENT | libc::ENOTDIR => "not_found",
            libc::EACCES | libc::EPERM | libc::EROFS => "denied",
            libc::EEXIST | libc::ENOTEMPTY => "exists",
            libc::EXDEV => "cross_device",
            libc::ENOSYS | libc::EOPNOTSUPP => "unsupported",
            _ => "io",
        };
        Self { tag, errno }
    }
}
pub(crate) type Result<T> = std::result::Result<T, Failure>;

#[derive(Clone, Copy, Debug)]
pub(crate) struct RegularOptions {
    pub bits: [bool; 7],
    pub mode: i64,
}
impl RegularOptions {
    pub(crate) fn new(bits: [bool; 7], mode: i64) -> Result<Self> {
        let [read, write, create, truncate, append, exclusive, _] = bits;
        if !(read || write)
            || ((truncate || append) && !write)
            || (exclusive && !create)
            || !(0..=0o7777).contains(&mode)
        {
            return Err(Failure::new("invalid"));
        }
        Ok(Self { bits, mode })
    }
}

pub(crate) fn time_shape(times: [(i64, i64); 2], pax: bool) -> Result<()> {
    for (s, ns) in times {
        if ns == -1 || ns == -2 {
            continue;
        }
        if !(0..1_000_000_000).contains(&ns) {
            return Err(Failure::new("invalid"));
        }
        let n = i128::from(s) * 1_000_000_000 + i128::from(ns);
        if pax && i64::try_from(n).is_err() {
            return Err(Failure::new("invalid"));
        }
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if (s as libc::time_t) as i128 != i128::from(s) {
            return Err(Failure::new("invalid"));
        }
    }
    Ok(())
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod platform {
    use super::*;
    use std::ffi::CString;
    use std::os::fd::{AsRawFd, FromRawFd, IntoRawFd};

    fn path(s: &str) -> Result<CString> {
        CString::new(s).map_err(|_| Failure::new("invalid"))
    }
    fn last() -> Failure {
        Failure::host(std::io::Error::last_os_error())
    }

    #[repr(align(8))]
    struct Buffer([u8; BUFFER_BYTES]);

    pub(crate) struct Directory {
        file: File,
        buffer: Buffer,
        pos: usize,
        end: usize,
        remaining: usize,
        eof: bool,
        terminal: Option<Failure>,
    }
    impl Directory {
        pub(crate) fn open(s: &str) -> Result<Self> {
            let p = path(s)?;
            // SAFETY: p is NUL terminated; flags request only a readable,
            // close-on-exec, final-nofollow directory descriptor.
            let fd = unsafe {
                libc::openat(
                    libc::AT_FDCWD,
                    p.as_ptr(),
                    libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                )
            };
            if fd < 0 {
                let mut e = last();
                if matches!(e.errno, libc::ENOTDIR | libc::ELOOP) {
                    e.tag = "invalid";
                }
                return Err(e);
            }
            Ok(Self {
                // SAFETY: fd is a newly owned descriptor.
                file: unsafe { File::from_raw_fd(fd) },
                buffer: Buffer([0; BUFFER_BYTES]),
                pos: 0,
                end: 0,
                remaining: 0,
                eof: false,
                terminal: None,
            })
        }
        /// Independently open the held directory, never duplicate its offset.
        pub(crate) fn open_at(parent: libc::c_int) -> Result<Self> {
            // SAFETY: the caller holds parent live; a new owned description
            // opens only dot as a final-nofollow readable directory.
            let fd = unsafe {
                libc::openat(
                    parent,
                    c".".as_ptr(),
                    libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                )
            };
            if fd < 0 {
                let mut e = last();
                if matches!(e.errno, libc::ENOTDIR | libc::ELOOP) {
                    e.tag = "invalid";
                }
                return Err(e);
            }
            Ok(Self {
                // SAFETY: openat just transferred unique descriptor ownership.
                file: unsafe { File::from_raw_fd(fd) },
                buffer: Buffer([0; BUFFER_BYTES]),
                pos: 0,
                end: 0,
                remaining: 0,
                eof: false,
                terminal: None,
            })
        }
        #[cfg(test)]
        pub(crate) fn replace_file_for_test(&mut self, file: File) {
            self.file = file;
        }
        #[cfg(test)]
        pub(crate) fn synthetic_for_test(file: File, names: &[&[u8]]) -> Self {
            let mut d = Self {
                file,
                buffer: Buffer([0; BUFFER_BYTES]),
                pos: 0,
                end: 0,
                remaining: 0,
                eof: false,
                terminal: None,
            };
            for name in names {
                #[cfg(target_os = "linux")]
                {
                    let len = (20 + name.len()).next_multiple_of(8);
                    let record = &mut d.buffer.0[d.end..d.end + len];
                    record[16..18].copy_from_slice(&(len as u16).to_ne_bytes());
                    record[19..19 + name.len()].copy_from_slice(name);
                    d.end += len;
                }
                #[cfg(target_os = "macos")]
                {
                    let len = (37 + name.len()).next_multiple_of(8);
                    let record = &mut d.buffer.0[d.end..d.end + len];
                    record[..4].copy_from_slice(&(len as u32).to_ne_bytes());
                    record[4..8].copy_from_slice(&0xa0000001u32.to_ne_bytes());
                    record[28..32].copy_from_slice(&8u32.to_ne_bytes());
                    record[32..36].copy_from_slice(&((name.len() + 1) as u32).to_ne_bytes());
                    record[36..36 + name.len()].copy_from_slice(name);
                    d.end += len;
                    d.remaining += 1;
                }
            }
            d
        }
        pub(crate) fn file(&self) -> &File {
            &self.file
        }
        pub(crate) fn close(self) -> Result<()> {
            let fd = self.file.into_raw_fd();
            // SAFETY: ownership was removed from File. Never retry close,
            // including EINTR; no destructor can close a reused fd.
            if unsafe { libc::close(fd) } == 0 {
                Ok(())
            } else {
                Err(last())
            }
        }
        pub(crate) fn next_name(&mut self) -> Result<Option<Vec<u8>>> {
            loop {
                let result = self.with_next_record(|name| {
                    if name == b"." || name == b".." {
                        return Ok(None);
                    }
                    let mut copied = Vec::new();
                    copied
                        .try_reserve_exact(name.len())
                        .map_err(|_| Failure::new("io"))?;
                    copied.extend_from_slice(name);
                    Ok(Some(copied))
                })?;
                match result {
                    None => return Ok(None),
                    Some(Ok(None)) => continue,
                    Some(result) => return result,
                }
            }
        }
        pub(crate) fn into_inventory(self, limits: [i64; 4]) -> Inventory {
            Inventory {
                directory: self,
                limits,
                entries: 0,
                bytes: 0,
                scanned: 0,
                terminal: None,
            }
        }
        pub(crate) fn with_next_record<R>(
            &mut self,
            f: impl FnOnce(&[u8]) -> R,
        ) -> Result<Option<R>> {
            if let Some(e) = self.terminal {
                return Err(e);
            }
            if self.eof {
                return Ok(None);
            }
            if self.pos == self.end {
                // Invalidate the exhausted batch before the next syscall.
                // A recoverable host error must not replay the old buffer
                // or decrement a stale Darwin entry count on the retry.
                self.pos = 0;
                self.end = 0;
                self.remaining = 0;
                self.buffer.0.fill(0);
                #[cfg(target_os = "linux")]
                let fetched = {
                    // SAFETY: a live directory fd and a fixed writable
                    // 4096-byte buffer; linux_dirent64 is parsed below.
                    let n = unsafe {
                        libc::syscall(
                            libc::SYS_getdents64,
                            self.file.as_raw_fd(),
                            self.buffer.0.as_mut_ptr(),
                            BUFFER_BYTES,
                        )
                    };
                    if n >= 0 {
                        Ok((n as usize, 0))
                    } else {
                        let mut e = last();
                        if e.errno == libc::EINVAL {
                            e.tag = "unsupported";
                        }
                        Err(e)
                    }
                };
                #[cfg(target_os = "macos")]
                let fetched = {
                    let mut attrs = libc::attrlist {
                        bitmapcount: libc::ATTR_BIT_MAP_COUNT,
                        reserved: 0,
                        commonattr: libc::ATTR_CMN_NAME
                            | libc::ATTR_CMN_RETURNED_ATTRS
                            | 0x20000000, /* ATTR_CMN_ERROR, published Darwin attribute bitmap */
                        volattr: 0,
                        dirattr: 0,
                        fileattr: 0,
                        forkattr: 0,
                    };
                    unsafe extern "C" {
                        fn getattrlistbulk(
                            fd: libc::c_int,
                            attrs: *mut libc::attrlist,
                            buffer: *mut libc::c_void,
                            bytes: usize,
                            options: u64,
                        ) -> libc::c_int;
                    }
                    // SAFETY: published attrlist ABI, aligned fixed buffer,
                    // no invalid-attribute packing and no other fd reader.
                    let n = unsafe {
                        getattrlistbulk(
                            self.file.as_raw_fd(),
                            &mut attrs,
                            self.buffer.0.as_mut_ptr().cast(),
                            BUFFER_BYTES,
                            0,
                        )
                    };
                    if n >= 0 {
                        Ok((if n == 0 { 0 } else { BUFFER_BYTES }, n as usize))
                    } else {
                        let mut e = last();
                        if e.errno == libc::ERANGE {
                            e.tag = "unsupported";
                        }
                        Err(e)
                    }
                };
                let (end, remaining) = match fetched {
                    Ok(pair) => pair,
                    Err(e) => {
                        if e.tag == "unsupported" {
                            self.terminal = Some(e);
                        }
                        return Err(e);
                    }
                };
                if end == 0 {
                    self.eof = true;
                    return Ok(None);
                }
                if end > BUFFER_BYTES || remaining > BUFFER_BYTES / 24 {
                    let e = Failure::new("io");
                    self.terminal = Some(e);
                    return Err(e);
                }
                self.end = end;
                self.remaining = remaining;
                if self.remaining > BUFFER_BYTES / 24 {
                    return Err(Failure::new("io"));
                }
            }
            #[cfg(target_os = "linux")]
            let parsed = parse_linux(&self.buffer.0[..self.end], self.pos);
            #[cfg(target_os = "macos")]
            let parsed = parse_darwin(&self.buffer.0[..self.end], self.pos);
            let (next, name) = match parsed {
                Ok(v) => v,
                Err(e) => {
                    self.terminal = Some(e);
                    return Err(e);
                }
            };
            self.pos = next;
            #[cfg(target_os = "macos")]
            {
                self.remaining -= 1;
                if self.remaining == 0 {
                    self.end = self.pos;
                }
            }
            Ok(Some(f(name?)))
        }
    }

    /// Inventory admission policy over the same bounded record parser.
    /// Names are copied only after every admission check; host-read errors
    /// latch inventory io without changing the stream adapter's recovery.
    pub(crate) struct Inventory {
        directory: Directory,
        limits: [i64; 4],
        entries: i64,
        bytes: i64,
        scanned: i64,
        terminal: Option<Failure>,
    }
    impl Inventory {
        pub(crate) fn file(&self) -> &File {
            self.directory.file()
        }
        pub(crate) fn close(self) -> Result<()> {
            self.directory.close()
        }
        #[cfg(test)]
        pub(crate) fn replace_file_for_test(&mut self, file: File) {
            self.directory.replace_file_for_test(file);
        }
        pub(crate) fn next_name(&mut self) -> Result<Option<Vec<u8>>> {
            let Self {
                directory,
                limits,
                entries,
                bytes,
                scanned,
                terminal,
            } = self;
            if let Some(e) = *terminal {
                return Err(e);
            }
            loop {
                let result = directory.with_next_record(|name| {
                    // Check before increment so even i64::MAX never wraps.
                    if *scanned >= limits[3] {
                        *terminal = Some(Failure::new("budget"));
                        return Err(Failure::new("budget"));
                    }
                    *scanned += 1;
                    if name == b"." || name == b".." {
                        return Ok(None);
                    }
                    let len = name.len() as i64;
                    if *entries >= limits[0] || len > limits[2] || len > limits[1] - *bytes {
                        return Err(Failure::new("budget"));
                    }
                    let mut copied = Vec::new();
                    copied
                        .try_reserve_exact(name.len())
                        .map_err(|_| Failure::new("io"))?;
                    copied.extend_from_slice(name);
                    *entries += 1;
                    *bytes += len;
                    Ok(Some(copied))
                });
                match result {
                    Err(mut e) => {
                        *terminal = Some(Failure::new("io"));
                        e.tag = "io";
                        return Err(e);
                    }
                    Ok(None) => return Ok(None),
                    Ok(Some(Ok(None))) => continue,
                    Ok(Some(result)) => return result,
                }
            }
        }
    }

    pub(crate) fn open_regular(s: &str, o: RegularOptions) -> Result<File> {
        let p = path(s)?;
        let [read, write, create, truncate, append, exclusive, nofollow] = o.bits;
        let mut flags = if read && write {
            libc::O_RDWR
        } else if write {
            libc::O_WRONLY
        } else {
            libc::O_RDONLY
        };
        flags |= libc::O_NONBLOCK | libc::O_CLOEXEC;
        for (on, bit) in [
            (create, libc::O_CREAT),
            (append, libc::O_APPEND),
            (exclusive, libc::O_EXCL),
            (nofollow, libc::O_NOFOLLOW),
        ] {
            if on {
                flags |= bit;
            }
        }
        // SAFETY: checked mode, exact access and a NUL-terminated path. There
        // is deliberately no O_TRUNC before descriptor classification.
        let fd = unsafe { libc::openat(libc::AT_FDCWD, p.as_ptr(), flags, o.mode as libc::c_uint) };
        if fd < 0 {
            let mut e = last();
            if e.errno == libc::ENXIO || (nofollow && e.errno == libc::ELOOP) {
                e.tag = "invalid";
            }
            return Err(e);
        }
        // SAFETY: newly owned descriptor. All failure paths drop it once;
        // errno is already captured independently of cleanup.
        let f = unsafe { File::from_raw_fd(fd) };
        let md = f.metadata().map_err(|e| Failure {
            tag: "io",
            errno: e.raw_os_error().unwrap_or(0),
        })?;
        if !md.is_file() {
            return Err(Failure::new("invalid"));
        }
        if truncate {
            f.set_len(0).map_err(|e| Failure {
                tag: "io",
                errno: e.raw_os_error().unwrap_or(0),
            })?;
        }
        Ok(f)
    }

    pub(crate) fn set_times(f: &File, times: [(i64, i64); 2]) -> Result<()> {
        let mut ts = [libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        }; 2];
        for (out, (s, ns)) in ts.iter_mut().zip(times) {
            out.tv_sec = if ns < 0 { 0 } else { s as libc::time_t };
            out.tv_nsec = match ns {
                -1 => libc::UTIME_NOW,
                -2 => libc::UTIME_OMIT,
                _ => ns as _,
            };
        }
        #[cfg(target_os = "linux")]
        // SAFETY: descriptor form of Linux utimensat, not a pathname wrapper;
        // validated timespecs, NULL path and zero flags.
        let rc = unsafe {
            libc::syscall(
                libc::SYS_utimensat,
                f.as_raw_fd(),
                std::ptr::null::<libc::c_char>(),
                ts.as_ptr(),
                0,
            )
        };
        #[cfg(target_os = "macos")]
        // SAFETY: two validated timespecs and the borrowed live descriptor.
        let rc = unsafe { libc::futimens(f.as_raw_fd(), ts.as_ptr()) };
        if rc == 0 {
            return Ok(());
        }
        let mut e = last();
        if matches!(e.errno, libc::EINVAL | libc::EOVERFLOW) {
            e.tag = "invalid";
        }
        Err(e)
    }

    #[cfg(target_os = "macos")]
    fn rename_parts(p: &std::ffi::CStr) -> Option<(CString, CString)> {
        let bytes = p.to_bytes();
        let (parent, name) = match bytes.iter().rposition(|&b| b == b'/') {
            Some(at) => (&bytes[..at], &bytes[at + 1..]),
            None => (&b"."[..], bytes),
        };
        if name.is_empty() || name == b"." || name == b".." {
            return None;
        }
        let parent = if parent.is_empty() { &b"/"[..] } else { parent };
        Some((CString::new(parent).ok()?, CString::new(name).ok()?))
    }

    #[cfg(target_os = "macos")]
    fn search_parent(p: &std::ffi::CStr) -> Result<File> {
        // SAFETY: NUL-terminated path; search-only directory rights and CLOEXEC.
        let fd =
            unsafe { libc::openat(libc::AT_FDCWD, p.as_ptr(), libc::O_SEARCH | libc::O_CLOEXEC) };
        if fd < 0 {
            return Err(last());
        }
        // SAFETY: fd is newly owned and remains held throughout the operation.
        Ok(unsafe { File::from_raw_fd(fd) })
    }

    #[cfg(target_os = "macos")]
    fn darwin_rename_noreplace(from: &std::ffi::CStr, to: &std::ffi::CStr) -> Result<()> {
        use std::os::unix::fs::MetadataExt;
        let finish = |rc| {
            if rc == 0 {
                Ok(())
            } else {
                let mut e = last();
                if e.errno == libc::EINVAL {
                    e.tag = "invalid";
                }
                Err(e)
            }
        };
        let (Some((from_parent, from_name)), Some((to_parent, to_name))) =
            (rename_parts(from), rename_parts(to))
        else {
            // SAFETY: preserve the host's treatment of root/special/trailing components.
            return finish(unsafe {
                libc::renameatx_np(
                    libc::AT_FDCWD,
                    from.as_ptr(),
                    libc::AT_FDCWD,
                    to.as_ptr(),
                    libc::RENAME_EXCL,
                )
            });
        };
        let from_dir = search_parent(&from_parent)?;
        let to_dir = search_parent(&to_parent)?;
        let from_md = from_dir.metadata().map_err(Failure::host)?;
        let to_md = to_dir.metadata().map_err(Failure::host)?;
        if from_md.dev() == to_md.dev()
            && from_md.ino() == to_md.ino()
            && from_name.as_bytes() == to_name.as_bytes()
        {
            // The held parents and identical final bytes identify one namespace
            // slot, regardless of parent-path renames or child replacement.
            // Linearize the refusal at this nofollow lookup; never rename here.
            let mut info = std::mem::MaybeUninit::<libc::stat>::uninit();
            // SAFETY: held searchable directory, NUL name, writable stat storage.
            let rc = unsafe {
                libc::fstatat(
                    from_dir.as_raw_fd(),
                    from_name.as_ptr(),
                    info.as_mut_ptr(),
                    libc::AT_SYMLINK_NOFOLLOW,
                )
            };
            return if rc == 0 {
                Err(Failure::new("exists"))
            } else {
                Err(last())
            };
        }
        // SAFETY: held searchable parents and final names; EXCL remains atomic.
        // Capture errno before either owned parent descriptor is dropped.
        finish(unsafe {
            libc::renameatx_np(
                from_dir.as_raw_fd(),
                from_name.as_ptr(),
                to_dir.as_raw_fd(),
                to_name.as_ptr(),
                libc::RENAME_EXCL,
            )
        })
    }

    pub(crate) fn rename_noreplace(from: &str, to: &str, pax: bool) -> Result<()> {
        let from = path(from)?;
        let to = path(to)?;
        #[cfg(target_os = "linux")]
        // SAFETY: two NUL-terminated paths, fixed native no-replace flag.
        let rc = unsafe {
            libc::syscall(
                libc::SYS_renameat2,
                libc::AT_FDCWD,
                from.as_ptr(),
                libc::AT_FDCWD,
                to.as_ptr(),
                1u32,
            )
        };
        #[cfg(target_os = "macos")]
        let rc = {
            darwin_rename_noreplace(&from, &to)?;
            0
        };
        if rc == 0 {
            return Ok(());
        }
        let mut e = last();
        if e.errno == libc::EINVAL {
            e.tag = if pax {
                "unsupported"
            } else if cfg!(target_os = "macos") {
                "invalid"
            } else {
                "io"
            };
        }
        Err(e)
    }

    fn component(name: &[u8]) -> Result<&[u8]> {
        if name.is_empty() || name.contains(&b'/') || name.contains(&0) {
            return Err(Failure::new("io"));
        }
        Ok(name)
    }
    #[cfg(any(target_os = "macos", test))]
    fn word(buf: &[u8], at: usize) -> Result<u32> {
        let bytes = buf
            .get(at..at.checked_add(4).ok_or(Failure::new("io"))?)
            .ok_or(Failure::new("io"))?;
        Ok(u32::from_ne_bytes(
            bytes.try_into().map_err(|_| Failure::new("io"))?,
        ))
    }
    type Parsed<'a> = Result<(usize, Result<&'a [u8]>)>;

    #[cfg(any(target_os = "linux", test))]
    fn parse_linux(buf: &[u8], pos: usize) -> Parsed<'_> {
        let rest = buf.get(pos..).ok_or(Failure::new("io"))?;
        if !pos.is_multiple_of(8) || rest.len() < 20 {
            return Err(Failure::new("io"));
        }
        let len = usize::from(u16::from_ne_bytes([rest[16], rest[17]]));
        if len < 24 || !len.is_multiple_of(8) || len > rest.len() {
            return Err(Failure::new("io"));
        }
        let area = &rest[19..len];
        let nul = area
            .iter()
            .position(|&b| b == 0)
            .ok_or(Failure::new("io"))?;
        Ok((pos + len, Ok(component(&area[..nul])?)))
    }

    #[cfg(any(target_os = "macos", test))]
    fn parse_darwin(buf: &[u8], pos: usize) -> Parsed<'_> {
        if !pos.is_multiple_of(8) {
            return Err(Failure::new("io"));
        }
        let len = word(buf, pos)? as usize;
        if len < 24 || !len.is_multiple_of(8) || len > buf.len().saturating_sub(pos) {
            return Err(Failure::new("io"));
        }
        let record = &buf[pos..pos + len];
        let bits = word(record, 4)?;
        // Published common-attribute bit values: NAME, ERROR, RETURNED_ATTRS.
        if bits & !(0x00000001 | 0x20000000 | 0x80000000) != 0
            || (8..24)
                .step_by(4)
                .any(|i| word(record, i).unwrap_or(1) != 0)
        {
            return Err(Failure::new("io"));
        }
        let mut field = 24;
        let error = if bits & 0x20000000 != 0 {
            let e = word(record, field)?;
            field += 4;
            e
        } else {
            0
        };
        if error != 0 {
            let error = i32::try_from(error).map_err(|_| Failure::new("io"))?;
            return Ok((
                pos + len,
                Err(Failure::host(std::io::Error::from_raw_os_error(error))),
            ));
        }
        if bits & 1 == 0 {
            return Err(Failure::new("io"));
        }
        let offset = word(record, field)? as i32;
        let bytes = word(record, field + 4)? as usize;
        let start = (field as i64)
            .checked_add(i64::from(offset))
            .and_then(|n| usize::try_from(n).ok())
            .ok_or(Failure::new("io"))?;
        let end = start.checked_add(bytes).ok_or(Failure::new("io"))?;
        if start < field + 8 || bytes < 2 || end > record.len() {
            return Err(Failure::new("io"));
        }
        let name = &record[start..end];
        if name.last() != Some(&0) {
            return Err(Failure::new("io"));
        }
        Ok((pos + len, Ok(component(&name[..name.len() - 1])?)))
    }
    #[cfg(test)]
    mod tests {
        use super::*;

        fn inventory_fixture_root(label: &str) -> std::path::PathBuf {
            let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../target/stream-host-tests")
                .join(format!("inventory-{label}-{}", std::process::id()));
            std::fs::create_dir_all(&root).unwrap();
            root
        }

        #[test]
        fn inventory_synthetic_records_preserve_scan_budget() {
            let root = inventory_fixture_root("scan");
            let d = Directory::synthetic_for_test(File::open(&root).unwrap(), &[b".", b"a"]);
            let mut c = d.into_inventory([8, 255, 255, 1]);
            assert_eq!(c.next_name(), Err(Failure::new("budget")));
            assert_eq!(c.next_name(), Err(Failure::new("budget")));
            c.close().unwrap();
            std::fs::remove_dir_all(root).unwrap();
        }

        #[test]
        fn inventory_io_remains_terminal_after_descriptor_repair() {
            let root = inventory_fixture_root("io");
            std::fs::write(root.join("regular"), b"not a directory").unwrap();
            let mut d = Directory::open(root.to_str().unwrap()).unwrap();
            d.replace_file_for_test(File::open(root.join("regular")).unwrap());
            let mut c = d.into_inventory([8, 255, 255, 8]);
            assert_eq!(
                c.next_name(),
                Err(Failure {
                    tag: "io",
                    errno: libc::ENOTDIR
                })
            );
            c.replace_file_for_test(File::open(&root).unwrap());
            assert_eq!(c.next_name(), Err(Failure::new("io")));
            c.close().unwrap();
            std::fs::remove_dir_all(root).unwrap();
        }

        #[test]
        fn directory_stream_linux_record_bounds() {
            let mut record = [0u8; 24];
            record[16..18].copy_from_slice(&24u16.to_ne_bytes());
            record[19] = b'a';
            assert_eq!(parse_linux(&record, 0).unwrap().1.unwrap(), b"a");
            for len in 0..24 {
                assert!(
                    parse_linux(&record[..len], 0).is_err(),
                    "short length {len}"
                );
            }
            for len in [0u16, 8, 19, 20, 23, 25, 32, u16::MAX] {
                let mut bad = record;
                bad[16..18].copy_from_slice(&len.to_ne_bytes());
                assert!(parse_linux(&bad, 0).is_err(), "bad d_reclen {len}");
            }
            let mut bad = record;
            bad[19..].fill(b'x');
            assert!(parse_linux(&bad, 0).is_err());
            bad = record;
            bad[19] = b'/';
            assert!(parse_linux(&bad, 0).is_err());
            assert!(parse_linux(&record, usize::MAX).is_err());
        }

        #[test]
        fn directory_stream_darwin_record_bounds() {
            let mut record = [0u8; 40];
            record[0..4].copy_from_slice(&40u32.to_ne_bytes());
            record[4..8].copy_from_slice(&0xa0000001u32.to_ne_bytes());
            record[28..32].copy_from_slice(&8u32.to_ne_bytes());
            record[32..36].copy_from_slice(&2u32.to_ne_bytes());
            record[36] = b'a';
            assert_eq!(parse_darwin(&record, 0).unwrap().1.unwrap(), b"a");
            for len in 0..40 {
                assert!(
                    parse_darwin(&record[..len], 0).is_err(),
                    "short group {len}"
                );
            }
            for offset in [i32::MIN, -1, 0, 7, 16, i32::MAX] {
                let mut bad = record;
                bad[28..32].copy_from_slice(&offset.to_ne_bytes());
                assert!(parse_darwin(&bad, 0).is_err(), "bad reference {offset}");
            }
            let mut bad = record;
            bad[37] = b'x';
            assert!(parse_darwin(&bad, 0).is_err());
            bad = record;
            bad[4..8].copy_from_slice(&0x80000000u32.to_ne_bytes());
            assert!(parse_darwin(&bad, 0).is_err());
            let mut error = [0u8; 32];
            error[0..4].copy_from_slice(&32u32.to_ne_bytes());
            error[4..8].copy_from_slice(&0xa0000000u32.to_ne_bytes());
            error[24..28].copy_from_slice(&(libc::ENOENT as u32).to_ne_bytes());
            let (next, result) = parse_darwin(&error, 0).unwrap();
            assert_eq!(next, 32);
            assert_eq!(result.unwrap_err().errno, libc::ENOENT);
        }

        #[test]
        fn directory_stream_buffer_bound() {
            assert!(std::mem::size_of::<Directory>() <= BUFFER_BYTES + 256);
            let mut record = [0u8; BUFFER_BYTES];
            record[16..18].copy_from_slice(&((BUFFER_BYTES + 8) as u16).to_ne_bytes());
            assert!(parse_linux(&record, 0).is_err());
            record[..4].copy_from_slice(&((BUFFER_BYTES + 8) as u32).to_ne_bytes());
            assert!(parse_darwin(&record, 0).is_err());
        }

        #[test]
        fn directory_stream_error_then_next_lifecycle() {
            let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../target/stream-host-tests")
                .join(format!("error-next-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&root);
            std::fs::create_dir_all(root.join("directory")).unwrap();
            std::fs::write(root.join("regular"), b"not a directory").unwrap();
            let mut d = Directory::open(root.join("directory").to_str().unwrap()).unwrap();
            // A fully consumed previous batch followed by a real syscall
            // error. The private adapter fixture substitutes an owned regular
            // fd; no language handle or foreign descriptor is dereferenced.
            d.pos = 24;
            d.end = 24;
            d.remaining = 0;
            d.file = File::open(root.join("regular")).unwrap();
            assert!(d.next_name().is_err(), "REFUSED nondirectory error fixture");
            assert!(
                (d.pos, d.end, d.remaining) == (0, 0, 0),
                "FAIL directory-stream-error-then-next-lifecycle stale batch survived an enumeration error"
            );
            d.file = Directory::open(root.join("directory").to_str().unwrap())
                .unwrap()
                .file;
            assert!(d.next_name().unwrap().is_none());
            d.close().unwrap();
            std::fs::remove_dir_all(root).unwrap();
        }

        #[test]
        fn directory_stream_pages_and_eof() {
            let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../target/stream-host-tests")
                .join(format!("pages-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&root);
            std::fs::create_dir_all(&root).unwrap();
            let expected: std::collections::BTreeSet<_> = (0..96)
                .map(|i| format!("{i:03}-{}", "n".repeat(100)).into_bytes())
                .collect();
            for name in &expected {
                std::fs::write(root.join(std::str::from_utf8(name).unwrap()), b"x").unwrap();
            }
            let mut d = Directory::open(root.to_str().unwrap()).unwrap();
            let mut got = std::collections::BTreeSet::new();
            while let Some(name) = d.next_name().unwrap() {
                assert!(got.insert(name));
            }
            assert_eq!(got, expected);
            std::fs::write(root.join("later"), b"new").unwrap();
            assert!(d.next_name().unwrap().is_none());
            d.close().unwrap();
            std::fs::remove_dir_all(root).unwrap();
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) use platform::*;

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
mod platform {
    use super::*;
    pub(crate) struct Directory;
    impl Directory {
        pub(crate) fn open(_: &str) -> Result<Self> {
            Err(Failure::new("unsupported"))
        }
        pub(crate) fn close(self) -> Result<()> {
            Err(Failure::new("unsupported"))
        }
    }
    pub(crate) fn open_regular(_: &str, o: RegularOptions) -> Result<File> {
        let _ = (o.bits, o.mode);
        Err(Failure::new("unsupported"))
    }
    pub(crate) fn set_times(_: &File, _: [(i64, i64); 2]) -> Result<()> {
        Err(Failure::new("unsupported"))
    }
    pub(crate) fn rename_noreplace(_: &str, _: &str, _: bool) -> Result<()> {
        Err(Failure::new("unsupported"))
    }
}
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub(crate) use platform::*;

#[cfg(test)]
mod validation_tests {
    use super::*;
    #[test]
    fn regular_open_boolean_table() {
        let valid = (0u8..128)
            .filter(|mask| {
                RegularOptions::new(std::array::from_fn(|i| mask & (1 << i) != 0), 0o600).is_ok()
            })
            .count();
        assert_eq!(valid, 54);
        assert!(RegularOptions::new([true, false, false, false, false, false, false], -1).is_err());
        assert!(
            RegularOptions::new([true, false, false, false, false, false, false], 0o10000).is_err()
        );
    }
    #[test]
    fn file_times_host_range_and_validation() {
        assert!(time_shape([(i64::MIN, -1), (i64::MAX, -2)], true).is_ok());
        assert!(time_shape([(0, -3), (0, 0)], false).is_err());
        assert!(time_shape([(0, 0), (0, 1_000_000_000)], false).is_err());
        assert!(time_shape([(4_294_967_295, 999_999_999), (-1, 1)], true).is_ok());
        assert!(time_shape([(9_223_372_036, 854_775_807), (0, -2)], true).is_ok());
        assert!(time_shape([(9_223_372_036, 854_775_808), (0, -2)], true).is_err());
        assert!(time_shape([(-9_223_372_037, 145_224_192), (0, -2)], true).is_ok());
        assert!(time_shape([(-9_223_372_037, 145_224_191), (0, -2)], true).is_err());
    }
}
