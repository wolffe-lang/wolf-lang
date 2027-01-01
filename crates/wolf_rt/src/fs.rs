//! The `73ea338` native fs/io runtime — the `5be3dd2` builtin family, real
//! filesystem, error rows only.
//!
//! Every entry returns a small ERROR CODE; lowering maps codes to the
//! module's interned row tags (coarsening undeclared tags to `io`,
//! exactly the checked executor's `errtag`) and builds the `!T` value —
//! the runtime never traps and never sees a tag name. Text results
//! materialize in the ambient region ([`crate::str`]'s design note)
//! and return as `{ptr, len}` pairs through caller out slots.
//!
//! The fd table answers the checked lane's numbers: sequential, never
//! reused, and a closed one misses (double close = `io`). A forged or
//! foreign fd is `io`, never a trap — same as checked. Since wolf-lang#668
//! (wolf-lang#661) a closed handle's storage is reused, where the
//! checked lane's vector still keeps a tombstone
//! ([`crate::handles`]).
//!
//! Semantics are `ubcheck.rs`'s `io_fs_builtin`, call for call:
//! `fs_read`'s 1 MiB clamp, `read_line`'s `\r` strip, `fs_read_text`'s
//! UTF-8 gate — parity is by construction.
//!
//! # `17ba766` (wolf-lang#51, #52): bytes, directories, modes, atomicity
//!
//! The `5be3dd2` nine covered TEXT files and nothing else. The additions
//! here are one theme in four parts, and every one of them is
//! `std::fs` only — no `#[cfg]`, no unixism, nothing that behaves
//! differently on the other side of a platform boundary. Where a
//! platform cannot do the thing, the answer is an ERROR ROW.
//!
//! - **Modes.** [`__wolf_rt_fs_open`]'s third parameter widened from a
//!   create flag to a MODE (see [`fs_mode`]). Mode 2 is a real
//!   `O_APPEND`/`FILE_APPEND_DATA` handle, so `std.fs.append_text`
//!   stops reading the file it is appending to. An unknown mode is
//!   [`fs_code::INVALID`], decided before the filesystem is touched.
//! - **Bytes.** `read_bytes`/`write_bytes` (whole file) and
//!   `read_chunk`/`write_chunk` (handle) carry `List[byte]` (wolf-lang#236,
//!   wolf-lang#231 — `List[int]`, the carrier s77/`e794ea7` established,
//!   before that), minted at exact capacity so a read charges its
//!   region one header plus the payload. No `utf8` row: a lone
//!   `0x80` is data, not a decode failure.
//! - **Directories.** `read_dir` lists ENTRY NAMES, **sorted** — see
//!   its doc for why the alternative is untestable. `create_dir` /
//!   `remove_dir` take a recursive flag.
//! - **Atomicity.** `rename` promises the EFFECT, never atomicity;
//!   [`__wolf_rt_fs_open`]'s mode 4 (create-new) is the one
//!   atomically-promisable primitive on all three tier-1 targets.
//!   Read [`__wolf_rt_fs_rename`] before building a durable-save
//!   idiom on top of it.

use std::fs::File;
use std::io::{BufRead as _, Read as _, Write as _};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::handles::Handles;
use crate::list::{new_list, push_int, push_str};
use crate::scratch::{clamp, with_read_buf};
use crate::str::{ambient_copy, view, write_pair, write_word};

/// Error codes of the fs family (lowering maps them to row tags).
///
/// 0–5 are `5be3dd2`'s. 6–8 are `17ba766`'s: `INVALID` is a caller mistake the
/// runtime decides itself (a mode outside [`fs_mode`], a byte list of
/// the wrong element width — an FFI caller's, since wolf-lang#236 typed the
/// argument `List[byte]`), while `EXISTS` and `CROSS_DEVICE`
/// come out of `io::ErrorKind` like `NOT_FOUND`/`DENIED` and take the
/// same checked-parity coarsening: a builtin whose row does not
/// declare the tag reports `io`.
pub mod fs_code {
    pub const OK: i64 = 0;
    pub const NOT_FOUND: i64 = 1;
    pub const DENIED: i64 = 2;
    pub const IO: i64 = 3;
    pub const UTF8: i64 = 4;
    pub const EOF: i64 = 5;
    pub const INVALID: i64 = 6;
    pub const EXISTS: i64 = 7;
    pub const CROSS_DEVICE: i64 = 8;
    /// wolf-lang#512 (wolf-lang#426, `[os.fs.seek]`): the handle has no offset
    /// to move or read at — a pipe, a fifo, a socket, a terminal
    /// (`ESPIPE`). A tag of its own because the response differs from
    /// `io`: a program falls back to reading forward.
    pub const UNSEEKABLE: i64 = 9;
    /// wolf-lang#712 (`[os.fs.mode]`, `[os.fs.symlink]`, `[os.fs.umask]`): the
    /// host has no such operation — windows has no permission bits, no
    /// umask and no unprivileged symbolic link. The fs family's first
    /// host refusal BY NAME; only the calls that declare the tag
    /// produce it.
    pub const UNSUPPORTED: i64 = 10;
    /// wolf-lang#848 (wolf-lang#820, #818; `[os.fs.lock]`, `[os.fs.nonblock]`): the
    /// host would have to wait, and the call does not — another open of
    /// the file holds a conflicting lock, or a non-blocking handle can
    /// take nothing now. Both are the host's `EWOULDBLOCK`/`EAGAIN`; only
    /// `fs_lock` and `fs_write_some` produce it, and both declare it.
    pub const BUSY: i64 = 11;
}

/// `fs_open_mode`'s mode argument. The set is deliberately small and
/// PORTABLE: every one of these five is an `OpenOptions` combination
/// with the same meaning on linux, macOS and windows.
pub mod fs_mode {
    /// Read-only; a missing file is `not_found` (`5be3dd2`'s `fs_open`).
    pub const READ: i64 = 0;
    /// Write-only, created if absent, TRUNCATED if present (`5be3dd2`'s
    /// `fs_create`).
    pub const WRITE: i64 = 1;
    /// Append-only, created if absent. Every write goes to the end of
    /// the file as it is at the moment of the write — the whole point
    /// of wolf-lang#52.
    pub const APPEND: i64 = 2;
    /// Read + write, created if absent, NOT truncated. The handle
    /// starts at offset 0.
    pub const READ_WRITE: i64 = 3;
    /// Read + write, and the create must WIN: an existing path is the
    /// `exists` row. This is the one primitive whose atomicity is
    /// promisable on every tier-1 target (`O_CREAT|O_EXCL`,
    /// `CREATE_NEW`) — lock files and unique temp names build on it.
    pub const CREATE_NEW: i64 = 4;
    /// Read-only, and the OPEN ITSELF may not park (wolf-lang#306,
    /// wolf-lang#289, `[os.fs.open]`): `O_NONBLOCK` rides the unix
    /// open, so a name that turns out to be a fifo with no writer
    /// answers a HANDLE at once instead of parking the calling hand
    /// until some writer appears. A regular file — every request that
    /// matters to a file server — is bit for bit mode [`READ`]: the
    /// flag has no effect on a regular file's open, read or write.
    /// What it buys is that a server stops paying a PATH stat to learn
    /// whether the name is safe to open and classifies from
    /// `fs_fstat` on the handle it already has (nginx's
    /// `ngx_open_file_wrapper` shape). windows has no such flag on
    /// this path and serves the mode as [`READ`], by name in the
    /// clause.
    pub const READ_NONBLOCK: i64 = 5;
    /// wolf-lang#848 (wolf-lang#820, `[os.fs.open.nofollow]`): a FLAG, not a mode —
    /// added to any of the six, it refuses a FINAL symbolic link
    /// (`O_NOFOLLOW`: the host's `ELOOP`, answered `invalid`) where the same
    /// open without it follows the link. A link in a middle component is
    /// followed either way. `mode & 15` is the mode; any other bit above it
    /// is `invalid`. windows has no such open on this path and refuses the
    /// flag `invalid`, by name, before the host is asked.
    pub const NOFOLLOW: i64 = 16;
    /// wolf-lang#1034 (wolf-lang#1032, `[os.fs.open.directory]`): a FLAG beside
    /// [`NOFOLLOW`] — the open is of a DIRECTORY or nothing (`O_DIRECTORY`:
    /// any other kind of file is the host's `ENOTDIR`, answered `invalid`,
    /// and a fifo is refused without being opened, so it cannot park). It
    /// rides the two read modes ([`READ`], [`READ_NONBLOCK`]) only; with any
    /// other mode it is `invalid` before the host (a directory is never
    /// opened for writing, and `O_CREAT` with it is `EINVAL` on linux and
    /// macOS, measured). windows refuses it `invalid`, by name, before the
    /// host, as it refuses [`NOFOLLOW`]. Bits above 32 stay `invalid`.
    pub const DIRECTORY: i64 = 32;
}

/// The open files, by handle. 0, 1 and 2 are never in it: those three
/// numbers are the process's standard streams (`[os.fs.std]`, wolf-lang#512 —
/// wolf-lang#424), so the first open answers 3 and [`std_stream`]
/// serves 0..2 for the calls that take them. A handle's number is never
/// reused and a closed one's storage always is (wolf-lang#668, wolf-lang#661 —
/// [`crate::handles`] has the scheme and the use-after-close argument).
static FILES: Mutex<Handles<File>> = Mutex::new(Handles::starting_at(FIRST_HANDLE as i64));

/// The first number an open answers (`[os.fs.std]`).
pub const FIRST_HANDLE: usize = 3;

pub(crate) fn code_of(e: &std::io::Error) -> i64 {
    os_error_record(e);
    match e.kind() {
        std::io::ErrorKind::NotFound => fs_code::NOT_FOUND,
        std::io::ErrorKind::PermissionDenied => fs_code::DENIED,
        std::io::ErrorKind::AlreadyExists => fs_code::EXISTS,
        std::io::ErrorKind::CrossesDevices => fs_code::CROSS_DEVICE,
        _ => fs_code::IO,
    }
}

// ------------- wolf-lang#627: the host's code beside the row (wolf-lang#407) --
//
// `[os.fs.error]`: a row says WHICH response a failure wants (`io`, …); the
// host's own number says WHY, for a diagnostic. It travels beside the
// row, never on it — a payload on the lowercase `io` would break the
// W0603 pact and every `io` arm downstream — in one task-local word:
// every fallible fs-family call clears it on entry and [`code_of`]
// records the host's number when the host refuses, so after a call it
// holds that call's errno (`GetLastError` on windows), or 0 when the
// call succeeded or its failure was decided before the host (a forged
// handle, a mode outside the set, `eof`). Tasks hold their worker
// thread until they return (`task/pool.rs`), so a thread-local is
// task-local for the life of one task, and `run_task` resets it.

thread_local! {
    static OS_ERROR: core::cell::Cell<i64> = const { core::cell::Cell::new(0) };
}

/// Clear the task's code: the entry of every fallible fs-family call,
/// and the start of every task on a reused worker.
pub fn os_error_clear() {
    let _ = OS_ERROR.try_with(|c| c.set(0));
}

/// Record the host's number for `e` (0 when `e` carries none — an error
/// std built itself). The net family records through this too since
/// wolf-lang#760 (wolf-lang#751).
pub(crate) fn os_error_record(e: &std::io::Error) {
    os_error_set(e.raw_os_error().map_or(0, i64::from));
}

/// Record `code` as the task's host number (wolf-lang#760: the net family's
/// numbers that do not arrive as an `io::Error`, such as the readiness
/// set's refusal).
pub(crate) fn os_error_set(code: i64) {
    let _ = OS_ERROR.try_with(|c| c.set(code));
}

/// `os_error() -> int` (`[os.fs.error]`): the host's error number for the
/// most recent fallible fs-family call on this task, or 0.
#[unsafe(no_mangle)]
pub extern "C" fn __wolf_rt_os_error() -> i64 {
    OS_ERROR.try_with(core::cell::Cell::get).unwrap_or(0)
}

/// The host's message for `code`, as std renders it without the
/// ` (os error N)` suffix std appends: `strerror`'s text on unix,
/// `FormatMessageW`'s on windows. Empty for a code at or below zero or
/// outside the host's `i32`.
pub fn os_error_text(code: i64) -> String {
    let Some(n) = i32::try_from(code).ok().filter(|n| *n > 0) else {
        return String::new();
    };
    let full = std::io::Error::from_raw_os_error(n).to_string();
    let suffix = format!(" (os error {n})");
    full.strip_suffix(&suffix)
        .unwrap_or(&full)
        .trim_end()
        .to_string()
}

/// `os_error_text(code) -> str` (`[os.fs.error]`), the pair through `out`.
///
/// # Safety
///
/// `out` must address 16 writable bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __wolf_rt_os_error_text(code: i64, out: i64) {
    let s = os_error_text(code);
    let p = ambient_copy(s.as_bytes());
    unsafe { write_pair(out, p as i64, s.len() as i64) };
}

/// A `SystemTime` as milliseconds from the Unix epoch, negative before
/// it. `None` when the value does not fit an `i64` (a clock far enough
/// off that a timestamp is meaningless) — the caller reports `io`.
fn unix_ms(t: SystemTime) -> Option<i64> {
    match t.duration_since(UNIX_EPOCH) {
        Ok(d) => i64::try_from(d.as_millis()).ok(),
        Err(before) => i64::try_from(before.duration().as_millis())
            .ok()
            .map(|ms| -ms),
    }
}

/// Materialize `bytes` as a `List[byte]` — one buffer at exact
/// capacity ([`crate::list::from_bytes`]) — and write its header
/// through `out`.
///
/// # Safety
///
/// `out` must address 8 writable bytes.
pub(crate) unsafe fn write_bytes_list(out: i64, bytes: &[u8]) {
    let hdr = crate::list::from_bytes(bytes);
    unsafe { write_word(out, hdr as i64) };
}

/// Materialize `bytes` as a `List[int]` — one `int` per octet — and
/// write its header through `out`. The pre-s136 byte carrier, kept for
/// the one producer whose clause still says `List[int]`: `os_random`
/// (`[os.random]`). Not a byte surface, so not one of #231's eight.
///
/// # Safety
///
/// `out` must address 8 writable bytes.
pub(crate) unsafe fn write_int_list(out: i64, bytes: &[u8]) {
    let hdr = new_list(8);
    for &b in bytes {
        push_int(hdr, i64::from(b));
    }
    unsafe { write_word(out, hdr as i64) };
}

unsafe fn write_text(out: i64, bytes: Vec<u8>) -> i64 {
    unsafe { write_text_from(out, &bytes) }
}

/// [`write_text`] from a borrowed slice (wolf-lang#649: the read family's bytes
/// sit in the thread's reusable buffer, not in a `Vec` of their own).
unsafe fn write_text_from(out: i64, bytes: &[u8]) -> i64 {
    unsafe { write_text_using(out, bytes, ambient_copy) }
}

unsafe fn write_text_using(
    out: i64,
    bytes: &[u8],
    copy_text: impl FnOnce(&[u8]) -> *const u8,
) -> i64 {
    match core::str::from_utf8(bytes) {
        Ok(s) => {
            let p = copy_text(s.as_bytes());
            unsafe { write_pair(out, p as i64, s.len() as i64) };
            fs_code::OK
        }
        Err(_) => fs_code::UTF8,
    }
}

/// `fs_read_text(path) -> str ! {not_found, denied, io, utf8}`.
///
/// # Safety
///
/// A valid str pair; `out` must address 16 writable bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __wolf_rt_fs_read_text(pp: i64, pl: i64, out: i64) -> i64 {
    let r = unsafe { fs_read_text_waits(pp, pl, out, crate::str::host_region_copy) };
    // SAFETY: the shim's last step; the body's locals are dropped.
    unsafe { crate::leave_if_killed() };
    r
}

/// The published host1 entry requires fresh process-root storage even
/// when a named region is active.
///
/// # Safety
///
/// A valid str pair; `out` must address 16 writable bytes.
pub(crate) unsafe fn fs_read_text_in_root(pp: i64, pl: i64, out: i64) -> i64 {
    let r = unsafe { fs_read_text_waits(pp, pl, out, ambient_copy) };
    // SAFETY: the shim's last step; the body's locals are dropped.
    unsafe { crate::leave_if_killed() };
    r
}

/// The shared read may wait for the host, so a killed task leaves in
/// the shim after the buffer has been dropped, not here.
unsafe fn fs_read_text_waits(
    pp: i64,
    pl: i64,
    out: i64,
    copy_text: impl FnOnce(&[u8]) -> *const u8,
) -> i64 {
    os_error_clear();
    let path = unsafe { view(pp, pl) };
    match std::fs::read(path) {
        Err(e) => code_of(&e),
        Ok(bytes) => unsafe { write_text_using(out, &bytes, copy_text) },
    }
}

/// `fs_write_text(path, contents) -> () ! {not_found, denied, io}`.
///
/// # Safety
///
/// Both pairs must be valid str pairs.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __wolf_rt_fs_write_text(pp: i64, pl: i64, cp: i64, cl: i64) -> i64 {
    let r = unsafe { fs_write_text_waits(pp, pl, cp, cl) };
    // SAFETY: the shim's last step; the body's locals are dropped.
    unsafe { crate::leave_if_killed() };
    r
}

/// [`__wolf_rt_fs_write_text`]'s body. It may wait for the host, so a killed task
/// leaves in the shim, not here (wolf-lang#1641).
unsafe fn fs_write_text_waits(pp: i64, pl: i64, cp: i64, cl: i64) -> i64 {
    os_error_clear();
    let (path, contents) = unsafe { (view(pp, pl), view(cp, cl)) };
    write_whole(path, contents.as_bytes())
}

/// The whole of a file: create or empty it, write `bytes`, close it
/// (`[os.fs.error]`). The close is the host's own, made once; a refusal
/// there is `io` with the host's number, whatever the number. An earlier
/// refusal keeps its answer, and the file is closed all the same.
fn write_whole(path: &str, bytes: &[u8]) -> i64 {
    let mut file = match File::create(path) {
        Ok(f) => f,
        Err(e) => return code_of(&e),
    };
    let wrote = file.write_all(bytes);
    let closed = close_file(file);
    if let Err(e) = wrote {
        return code_of(&e);
    }
    match closed {
        Ok(()) => fs_code::OK,
        Err(e) => {
            os_error_record(&e);
            fs_code::IO
        }
    }
}

/// The `OpenOptions` of one of [`fs_mode`]'s six modes, or `None` for a
/// mode outside the set (`invalid`). Shared by the open family and by
/// `fs_open_perm` (wolf-lang#712, [`crate::fs_change`]), which adds the
/// creation's permission bits to the same options. wolf-lang#848: the mode may
/// carry [`fs_mode::NOFOLLOW`] (`O_NOFOLLOW` beside the mode's own flags;
/// windows: `None`, the flag refused by name). wolf-lang#1034: and
/// [`fs_mode::DIRECTORY`] (`O_DIRECTORY`), on the two read modes only
/// (`None` beside any other; windows: `None`, by name).
pub(crate) fn open_options(mode: i64) -> Option<std::fs::OpenOptions> {
    let nofollow = mode & fs_mode::NOFOLLOW != 0;
    let directory = mode & fs_mode::DIRECTORY != 0;
    let mode = mode & !(fs_mode::NOFOLLOW | fs_mode::DIRECTORY);
    if (nofollow || directory) && !cfg!(unix) {
        return None;
    }
    if directory && mode != fs_mode::READ && mode != fs_mode::READ_NONBLOCK {
        return None;
    }
    let mut o = std::fs::OpenOptions::new();
    #[cfg(unix)]
    let extra = {
        let mut x = 0;
        if nofollow {
            x |= libc::O_NOFOLLOW;
        }
        if directory {
            x |= libc::O_DIRECTORY;
        }
        x
    };
    #[cfg(unix)]
    if extra != 0 {
        use std::os::unix::fs::OpenOptionsExt as _;
        // Mode 5 sets its own custom flags below, with these beside.
        o.custom_flags(extra);
    }
    match mode {
        fs_mode::READ => o.read(true),
        fs_mode::WRITE => o.write(true).create(true).truncate(true),
        fs_mode::APPEND => o.append(true).create(true),
        fs_mode::READ_WRITE => o.read(true).write(true).create(true),
        fs_mode::CREATE_NEW => o.read(true).write(true).create_new(true),
        // wolf-lang#306 (#289): the same read open, carrying `O_NONBLOCK` on
        // the hosts that have it — one flag on the open the program
        // was going to make anyway, never a second call. windows has
        // no equivalent here and serves the mode as READ.
        fs_mode::READ_NONBLOCK => {
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt as _;
                o.read(true).custom_flags(libc::O_NONBLOCK | extra)
            }
            #[cfg(not(unix))]
            {
                o.read(true)
            }
        }
        _ => return None,
    };
    Some(o)
}

/// Every open that may park goes through this: a listened signal cannot
/// make it miss its partner (`signal::whole_open`; a host without the
/// signal surface has no listened signal).
pub(crate) fn whole_open<R: Send>(
    is_fifo: impl FnOnce() -> bool,
    open: impl Fn() -> R + Sync,
) -> R {
    #[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
    {
        crate::signal::whole_open(is_fifo, open)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
    {
        let _ = is_fifo;
        open()
    }
}

/// [`whole_open`] of a path.
pub(crate) fn open_path(opts: &std::fs::OpenOptions, path: &str) -> std::io::Result<File> {
    let is_fifo = || {
        #[cfg(unix)]
        {
            use std::os::unix::fs::FileTypeExt as _;
            std::fs::metadata(path).is_ok_and(|m| m.file_type().is_fifo())
        }
        #[cfg(not(unix))]
        {
            false
        }
    };
    whole_open(is_fifo, || opts.open(path))
}

/// The open family: the fd (>= 0), or `-code` on failure.
///
/// `fs_open(path)` is mode [`fs_mode::READ`], `fs_create(path)` is
/// mode [`fs_mode::WRITE`], and `fs_open_mode(path, mode)` passes the
/// caller's own — `5be3dd2`'s two entries are the two modes it happened to
/// have, so widening the flag kept every existing call site exact.
/// A mode outside [`fs_mode`] is `-`[`fs_code::INVALID`], decided
/// before the filesystem is touched.
///
/// # Safety
///
/// A valid str pair.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __wolf_rt_fs_open(pp: i64, pl: i64, mode: i64) -> i64 {
    let r = unsafe { fs_open_waits(pp, pl, mode) };
    // SAFETY: the shim's last step; the body's locals are dropped.
    unsafe { crate::leave_if_killed() };
    r
}

/// [`__wolf_rt_fs_open`]'s body. It may wait for the host, so a killed task
/// leaves in the shim, not here (wolf-lang#1641).
unsafe fn fs_open_waits(pp: i64, pl: i64, mode: i64) -> i64 {
    os_error_clear();
    let path = unsafe { view(pp, pl) };
    let Some(opts) = open_options(mode) else {
        return -fs_code::INVALID;
    };
    match open_path(&opts, path) {
        Err(e) => -open_code(&e, mode),
        Ok(f) => mint_file(f),
    }
}

/// The code of a failed open of `mode` (wolf-lang#848, `[os.fs.open.nofollow]`):
/// under [`fs_mode::NOFOLLOW`] the host's refusal of a final symbolic link
/// — `ELOOP` (linux, macOS; freebsd's `EMLINK`) — is `invalid`, its number
/// in `os_error()`; everything else is the family's mapping. wolf-lang#1034
/// (`[os.fs.open.directory]`): under [`fs_mode::DIRECTORY`] the host's
/// refusal of a name that is not a directory (`ENOTDIR`) is `invalid`
/// too; an open without the bit keeps every answer it had.
pub(crate) fn open_code(e: &std::io::Error, mode: i64) -> i64 {
    #[cfg(unix)]
    if mode & fs_mode::NOFOLLOW != 0 {
        let link = if cfg!(target_os = "freebsd") {
            libc::EMLINK
        } else {
            libc::ELOOP
        };
        if e.raw_os_error() == Some(link) {
            os_error_record(e);
            return fs_code::INVALID;
        }
    }
    #[cfg(unix)]
    if mode & fs_mode::DIRECTORY != 0 && e.raw_os_error() == Some(libc::ENOTDIR) {
        os_error_record(e);
        return fs_code::INVALID;
    }
    let _ = mode;
    code_of(e)
}

/// `fs_read(fd, max) -> str ! {eof, io, utf8}` — one read of at most
/// `max` bytes (clamped to 1 MiB, the checked lane's clamp); 0 bytes
/// at a positive `max` is `eof`.
///
/// # Safety
///
/// `out` must address 16 writable bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __wolf_rt_fs_read(fd: i64, max: i64, out: i64) -> i64 {
    let r = unsafe { fs_read_waits(fd, max, out) };
    // SAFETY: the shim's last step; the body's locals are dropped.
    unsafe { crate::leave_if_killed() };
    r
}

/// [`__wolf_rt_fs_read`]'s body. It may wait for the host, so a killed task
/// leaves in the shim, not here (wolf-lang#1641).
unsafe fn fs_read_waits(fd: i64, max: i64, out: i64) -> i64 {
    os_error_clear();
    // wolf-lang#627 (#405, `[os.fs.std]`): 0, 1 and 2 read the descriptor itself.
    if is_std(fd) {
        if max <= 0 {
            let p = ambient_copy(b"");
            unsafe { write_pair(out, p as i64, 0) };
            return fs_code::OK;
        }
        // wolf-lang#649 (#635): the thread's reusable buffer, not a zeroed one.
        return with_read_buf(clamp(max), |buf| match std_read(fd, buf) {
            None => fs_code::IO,
            Some(Err(e)) => code_of(&e),
            Some(Ok(0)) => fs_code::EOF,
            Some(Ok(n)) => unsafe { write_text_from(out, &buf[..n]) },
        });
    }
    // `17ba766`: the HANDLE is checked before the size. It used to be the
    // other way round here and the other way round again in the
    // checked lane, so `fs_read(closed_fd, 0)` was `ok("")` natively
    // and `io` under the executor — a cross-lane divergence #40 left
    // behind. A forged handle is `io` whatever `max` says.
    let mut files = FILES.lock().unwrap_or_else(|p| p.into_inner());
    if files.get(fd).is_none() {
        return fs_code::IO;
    }
    if max <= 0 {
        let p = ambient_copy(b"");
        unsafe { write_pair(out, p as i64, 0) };
        return fs_code::OK;
    }
    with_read_buf(clamp(max), |buf| {
        let r = files
            .get_mut(fd)
            .expect("the handle was checked above")
            .read(buf);
        // wolf-lang#649: the table is released before the copy out, as
        // `fs_read_chunk` always did.
        drop(files);
        match r {
            Err(e) => code_of(&e),
            Ok(0) => fs_code::EOF,
            Ok(n) => unsafe { write_text_from(out, &buf[..n]) },
        }
    })
}

/// `fs_write(fd, s) -> () ! {io}`.
///
/// # Safety
///
/// A valid str pair.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __wolf_rt_fs_write(fd: i64, sp: i64, sl: i64) -> i64 {
    let r = unsafe { fs_write_waits(fd, sp, sl) };
    // SAFETY: the shim's last step; the body's locals are dropped.
    unsafe { crate::leave_if_killed() };
    r
}

/// [`__wolf_rt_fs_write`]'s body. It may wait for the host, so a killed task
/// leaves in the shim, not here (wolf-lang#1641).
unsafe fn fs_write_waits(fd: i64, sp: i64, sl: i64) -> i64 {
    os_error_clear();
    let s = unsafe { view(sp, sl) };
    // wolf-lang#627 (#405, `[os.fs.std]`): 0, 1 and 2 write the descriptor itself.
    if is_std(fd) {
        return match std_write(fd, s.as_bytes()) {
            None => fs_code::IO,
            Some(Err(e)) => code_of(&e),
            Some(Ok(())) => fs_code::OK,
        };
    }
    let mut files = FILES.lock().unwrap_or_else(|p| p.into_inner());
    let Some(f) = files.get_mut(fd) else {
        return fs_code::IO;
    };
    match f.write_all(s.as_bytes()) {
        Err(e) => code_of(&e),
        Ok(()) => fs_code::OK,
    }
}

/// wolf-lang#1399: the test-only close adapter. A row installs one on its
/// own thread to stand in for the host's `close(2)` of the handles
/// `fs_close` gives up there: the adapter is handed the descriptor, must
/// close it (the table has let it go), and answers as the host would.
/// Absent from every runtime a program links.
#[cfg(all(test, unix))]
pub(crate) mod close_adapter {
    use std::cell::Cell;
    use std::os::fd::RawFd;

    /// The adapter's shape: the descriptor in, the host's answer out.
    pub(crate) type Adapter = fn(RawFd) -> std::io::Result<()>;

    thread_local! {
        pub(crate) static ADAPTER: Cell<Option<Adapter>> = const { Cell::new(None) };
    }

    /// Install (`Some`) or remove (`None`) this thread's adapter.
    pub(crate) fn set(a: Option<Adapter>) {
        ADAPTER.with(|c| c.set(a));
    }
}

/// `fs_close(fd) -> () ! {io}` — the handle leaves the table for good
/// (its number is never answered again, its storage is reused); double
/// close is `io`. wolf-lang#1399 (`[os.fs.error]`): a close the host
/// refuses is `io` with the host's number in `os_error()`; the handle has
/// left the table all the same.
#[unsafe(no_mangle)]
pub extern "C" fn __wolf_rt_fs_close(fd: i64) -> i64 {
    os_error_clear();
    let mut files = FILES.lock().unwrap_or_else(|p| p.into_inner());
    // The table gives the entry up under its lock; the host's close
    // runs after the lock is released.
    let gone = files.remove(fd);
    drop(files);
    match gone {
        Some(file) => {
            // wolf-lang#1102 (`[os.ready.set]`): the handle leaves every readiness set
            // while its descriptor is still open.
            crate::ready::forget(crate::ready::Table::Fs, fd);
            match close_file(file) {
                Ok(()) => fs_code::OK,
                Err(e) => code_of(&e),
            }
        }
        None => fs_code::IO,
    }
}

/// wolf-lang#1399: the host's close of a file the table gave up, with the
/// host's answer. A `File`'s drop closes its descriptor and discards that
/// answer, and some write errors arrive only there (a network file
/// system's delayed write-back, `EIO`, `ENOSPC`). The close is made ONCE
/// and never retried, `EINTR` included: whatever it answers, the
/// descriptor is no longer this file's, and a second close could close
/// whatever file took the number meanwhile. Windows keeps the drop.
#[cfg(unix)]
fn close_file(file: File) -> std::io::Result<()> {
    use std::os::fd::IntoRawFd as _;
    let fd = file.into_raw_fd();
    #[cfg(test)]
    if let Some(adapter) = close_adapter::ADAPTER.with(std::cell::Cell::get) {
        return adapter(fd);
    }
    // SAFETY: `into_raw_fd` took the descriptor out of the `File`, so
    // nothing else closes it; it is closed here once.
    if unsafe { libc::close(fd) } == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

#[cfg(not(unix))]
fn close_file(file: File) -> std::io::Result<()> {
    drop(file);
    Ok(())
}

/// `fs_remove(path) -> () ! {not_found, denied, io}`.
///
/// # Safety
///
/// A valid str pair.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __wolf_rt_fs_remove(pp: i64, pl: i64) -> i64 {
    os_error_clear();
    let path = unsafe { view(pp, pl) };
    match std::fs::remove_file(path) {
        Err(e) => code_of(&e),
        Ok(()) => fs_code::OK,
    }
}

/// `fs_exists(path) -> bool` — 1/0, never a row.
///
/// # Safety
///
/// A valid str pair.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __wolf_rt_fs_exists(pp: i64, pl: i64) -> i64 {
    let path = unsafe { view(pp, pl) };
    i64::from(std::path::Path::new(path).exists())
}

// ------------------------------------- `17ba766`: bytes (wolf-lang#51) --

/// `fs_read_bytes(path) -> List[byte] ! {not_found, denied, io}` — the
/// whole file as bytes (`List[byte]` since wolf-lang#236, wolf-lang#231: one
/// ledger byte per payload byte). No `utf8` row: bytes are bytes.
///
/// # Safety
///
/// A valid str pair; `out` must address 8 writable bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __wolf_rt_fs_read_bytes(pp: i64, pl: i64, out: i64) -> i64 {
    let r = unsafe { fs_read_bytes_waits(pp, pl, out) };
    // SAFETY: the shim's last step; the body's locals are dropped.
    unsafe { crate::leave_if_killed() };
    r
}

/// [`__wolf_rt_fs_read_bytes`]'s body. It may wait for the host, so a killed task
/// leaves in the shim, not here (wolf-lang#1641).
unsafe fn fs_read_bytes_waits(pp: i64, pl: i64, out: i64) -> i64 {
    os_error_clear();
    let path = unsafe { view(pp, pl) };
    match std::fs::read(path) {
        Err(e) => code_of(&e),
        Ok(bytes) => {
            unsafe { write_bytes_list(out, &bytes) };
            fs_code::OK
        }
    }
}

/// `fs_write_bytes(path, bytes) -> () ! {not_found, denied, invalid,
/// io}` — the whole file from a `List[byte]`; a list of the wrong
/// element width (an FFI caller's, never typed code's) is `invalid`
/// and nothing is written.
///
/// # Safety
///
/// A valid str pair; `hdr` a live `List[byte]` header.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __wolf_rt_fs_write_bytes(pp: i64, pl: i64, hdr: i64) -> i64 {
    let r = unsafe { fs_write_bytes_waits(pp, pl, hdr) };
    // SAFETY: the shim's last step; the body's locals are dropped.
    unsafe { crate::leave_if_killed() };
    r
}

/// [`__wolf_rt_fs_write_bytes`]'s body. It may wait for the host, so a killed task
/// leaves in the shim, not here (wolf-lang#1641).
unsafe fn fs_write_bytes_waits(pp: i64, pl: i64, hdr: i64) -> i64 {
    os_error_clear();
    let path = unsafe { view(pp, pl) };
    // The list is written from where it lies: its header is live and
    // unchanged for the call.
    let Some(bytes) = (unsafe { crate::list::u8_elems(hdr) }) else {
        return fs_code::INVALID;
    };
    write_whole(path, bytes)
}

/// `fs_read_chunk(fd, max) -> List[byte] ! {eof, io}` — the byte twin
/// of `fs_read`, with the identical 1 MiB clamp and the identical
/// "0 bytes at a positive `max` is `eof`" rule. Unlike `fs_read` it
/// cannot land inside a code point, so a chunked reader over binary
/// input is finally expressible.
///
/// # Safety
///
/// `out` must address 8 writable bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __wolf_rt_fs_read_chunk(fd: i64, max: i64, out: i64) -> i64 {
    let r = unsafe { fs_read_chunk_waits(fd, max, out) };
    // SAFETY: the shim's last step; the body's locals are dropped.
    unsafe { crate::leave_if_killed() };
    r
}

/// [`__wolf_rt_fs_read_chunk`]'s body. It may wait for the host, so a killed task
/// leaves in the shim, not here (wolf-lang#1641).
unsafe fn fs_read_chunk_waits(fd: i64, max: i64, out: i64) -> i64 {
    os_error_clear();
    // wolf-lang#627 (#405, `[os.fs.std]`): 0, 1 and 2 read the descriptor itself,
    // outside the table lock (a pipe parks the read).
    if is_std(fd) {
        if max <= 0 {
            unsafe { write_bytes_list(out, b"") };
            return fs_code::OK;
        }
        return with_read_buf(clamp(max), |buf| match std_read(fd, buf) {
            None => fs_code::IO,
            Some(Err(e)) => code_of(&e),
            Some(Ok(0)) => fs_code::EOF,
            Some(Ok(n)) => {
                unsafe { write_bytes_list(out, &buf[..n]) };
                fs_code::OK
            }
        });
    }
    // Handle first, size second — `fs_read`'s order, on both lanes.
    let mut files = FILES.lock().unwrap_or_else(|p| p.into_inner());
    if files.get(fd).is_none() {
        return fs_code::IO;
    }
    if max <= 0 {
        unsafe { write_bytes_list(out, b"") };
        return fs_code::OK;
    }
    // wolf-lang#649 (#635): the thread's reusable buffer, not a zeroed one.
    with_read_buf(clamp(max), |buf| {
        let r = files
            .get_mut(fd)
            .expect("the handle was checked above")
            .read(buf);
        // The fd table is released before the list is minted: allocation
        // is the ambient region's business and has no reason to sit behind
        // the fs lock.
        drop(files);
        match r {
            Err(e) => code_of(&e),
            Ok(0) => fs_code::EOF,
            Ok(n) => {
                unsafe { write_bytes_list(out, &buf[..n]) };
                fs_code::OK
            }
        }
    })
}

/// `fs_write_chunk(fd, bytes) -> () ! {invalid, io}` — `bytes` a
/// `List[byte]` (wolf-lang#236).
///
/// # Safety
///
/// `hdr` must be a live `List[byte]` header.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __wolf_rt_fs_write_chunk(fd: i64, hdr: i64) -> i64 {
    let r = unsafe { fs_write_chunk_waits(fd, hdr) };
    // SAFETY: the shim's last step; the body's locals are dropped.
    unsafe { crate::leave_if_killed() };
    r
}

/// [`__wolf_rt_fs_write_chunk`]'s body. It may wait for the host, so a killed task
/// leaves in the shim, not here (wolf-lang#1641).
unsafe fn fs_write_chunk_waits(fd: i64, hdr: i64) -> i64 {
    os_error_clear();
    let Some(bytes) = (unsafe { crate::list::u8_elems(hdr) }) else {
        return fs_code::INVALID;
    };
    // wolf-lang#627 (#405, `[os.fs.std]`): 0, 1 and 2 write the descriptor itself.
    if is_std(fd) {
        return match std_write(fd, bytes) {
            None => fs_code::IO,
            Some(Err(e)) => code_of(&e),
            Some(Ok(())) => fs_code::OK,
        };
    }
    let mut files = FILES.lock().unwrap_or_else(|p| p.into_inner());
    let Some(f) = files.get_mut(fd) else {
        return fs_code::IO;
    };
    match f.write_all(bytes) {
        Err(e) => code_of(&e),
        Ok(()) => fs_code::OK,
    }
}

// ------------------------------- `17ba766`: directories (wolf-lang#51) --

/// `fs_read_dir(path) -> List[str] ! {not_found, denied, utf8, io}` —
/// the directory's ENTRY NAMES (not paths: joining is the caller's,
/// and a name is the one part of a directory record every tier-1
/// platform agrees on). `.` and `..` never appear.
///
/// **SORTED**, byte-wise, and that is a promise, not an accident.
/// Directory iteration order is a filesystem's private business —
/// ext4's htree hashes, APFS and NTFS index differently, and the same
/// directory reorders itself after inserts — so an unsorted listing
/// makes every test written against it pass on its author's machine
/// and fail in CI. The cost is one sort of an already-materialized
/// list. A caller that genuinely wants raw order needs a builtin whose
/// NAME says so; there is deliberately no flag.
///
/// A name the host holds in bytes this `str` tier cannot represent
/// (non-UTF-8 on linux, an unpaired surrogate on windows) fails the
/// whole listing with `utf8` rather than being silently dropped:
/// silently dropping it would make `read_dir` misreport the directory
/// with no way for the program to notice. The row is recoverable, and
/// it narrows without breaking anyone the day wolf grows an OS-string
/// type.
///
/// # Safety
///
/// A valid str pair; `out` must address 8 writable bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __wolf_rt_fs_read_dir(pp: i64, pl: i64, out: i64) -> i64 {
    os_error_clear();
    let path = unsafe { view(pp, pl) };
    let entries = match std::fs::read_dir(path) {
        Err(e) => return code_of(&e),
        Ok(rd) => rd,
    };
    let mut names: Vec<String> = Vec::new();
    for entry in entries {
        match entry {
            Err(e) => return code_of(&e),
            Ok(e) => match e.file_name().into_string() {
                Ok(n) => names.push(n),
                Err(_) => return fs_code::UTF8,
            },
        }
    }
    names.sort();
    let hdr = new_list(16);
    for n in &names {
        push_str(hdr, n);
    }
    unsafe { write_word(out, hdr as i64) };
    fs_code::OK
}

/// `fs_create_dir(path)` (all = 0) / `fs_create_dir_all(path)`
/// (all = 1) `-> () ! {exists, not_found, denied, io}`.
///
/// The single-level form is strict: an existing path is `exists`, a
/// missing parent is `not_found`. The recursive form creates the
/// parents and is idempotent — an already-present directory is OK,
/// which is what makes it the one to reach for before a write.
///
/// # Safety
///
/// A valid str pair.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __wolf_rt_fs_create_dir(pp: i64, pl: i64, all: i64) -> i64 {
    os_error_clear();
    let path = unsafe { view(pp, pl) };
    let r = if all == 0 {
        std::fs::create_dir(path)
    } else {
        std::fs::create_dir_all(path)
    };
    match r {
        Err(e) => code_of(&e),
        Ok(()) => fs_code::OK,
    }
}

/// `fs_remove_dir(path)` (all = 0) / `fs_remove_dir_all(path)`
/// (all = 1) `-> () ! {not_found, denied, io}`.
///
/// The single-level form removes an EMPTY directory only; a non-empty
/// one is `io` (the platforms disagree on the errno's identity, and
/// rule 3 of the taxonomy is one tag per actionable response — the
/// response to both is the same). The recursive form is the inverse of
/// `create_dir_all`, so a program that made a tree can unmake it.
///
/// # Safety
///
/// A valid str pair.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __wolf_rt_fs_remove_dir(pp: i64, pl: i64, all: i64) -> i64 {
    os_error_clear();
    let path = unsafe { view(pp, pl) };
    let r = if all == 0 {
        std::fs::remove_dir(path)
    } else {
        std::fs::remove_dir_all(path)
    };
    match r {
        Err(e) => code_of(&e),
        Ok(()) => fs_code::OK,
    }
}

// ---------------------------------- `17ba766`: metadata (wolf-lang#51) --

/// `fs_is_file(path)` (want = 0) / `fs_is_dir(path)` (want = 1) —
/// 1/0, never a row, following symlinks. TOTAL like `fs_exists`: an
/// unreadable or missing path is simply not a file and not a
/// directory, so `exists` can finally say WHAT exists.
///
/// # Safety
///
/// A valid str pair.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __wolf_rt_fs_is(pp: i64, pl: i64, want: i64) -> i64 {
    let path = unsafe { view(pp, pl) };
    let Ok(md) = std::fs::metadata(path) else {
        return 0;
    };
    i64::from(if want == 0 { md.is_file() } else { md.is_dir() })
}

/// `fs_size(path)` (which = 0) / `fs_modified_ms(path)` (which = 1)
/// `-> int ! {not_found, denied, io}`.
///
/// `size` is bytes. `modified_ms` is milliseconds from the Unix epoch,
/// negative before it — the `time_unix_ms` unit, so the two are
/// comparable without a conversion nobody would get right. A host that
/// cannot report a modification time, or reports one outside `i64`
/// milliseconds, is `io`: there is no `unsupported` tag because there
/// is no different response to it.
///
/// # Safety
///
/// A valid str pair; `out` must address 8 writable bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __wolf_rt_fs_stat(pp: i64, pl: i64, which: i64, out: i64) -> i64 {
    os_error_clear();
    let path = unsafe { view(pp, pl) };
    let md = match std::fs::metadata(path) {
        Err(e) => return code_of(&e),
        Ok(m) => m,
    };
    let v = match which {
        0 => match i64::try_from(md.len()) {
            Ok(n) => n,
            Err(_) => return fs_code::IO,
        },
        1 => match md.modified().ok().and_then(unix_ms) {
            Some(ms) => ms,
            None => return fs_code::IO,
        },
        _ => return fs_code::INVALID,
    };
    unsafe { write_word(out, v) };
    fs_code::OK
}

// ---------------------- wolf-lang#269: the stat on a handle (wolf-lang#261) --

/// `fs_fstat(fd) -> List[int] ! {not_found, denied, io}` — `[kind,
/// size, modified_ms]` from ONE `metadata()` on the open handle:
/// nginx's `open` + `fstat`, where a wolf file server was paying path
/// stats for each answer (#261). `kind` is 0 for a regular file, 1 for
/// a directory, 2 for anything else (a fifo, a socket, a device);
/// `size` and `modified_ms` are [`__wolf_rt_fs_stat`]'s words, in its
/// units and with its `io` for a value outside `i64`. A closed or
/// forged handle is `io`, the family's rule.
///
/// The row set is the path stat's — `not_found` and `denied` are
/// declared so a caller can write one handler for both spellings —
/// though on an open handle the hosts answer `io` for nearly
/// everything: the entry is already resolved.
///
/// Host posture: linux, macOS and freebsd open a directory read-only
/// (`fs_open` on a directory succeeds), so `kind` 1 is reachable there.
/// Windows refuses to open a directory as a file (`denied` from
/// `fs_open` — `CreateFileW` without `FILE_FLAG_BACKUP_SEMANTICS`), so
/// on windows every handle this call sees is a file or a device, and
/// a server classifies directories by path there, as it did before.
/// That difference is `fs_open`'s and is stated, not papered.
///
/// wolf-lang#512 (wolf-lang#424, `[os.fs.std]`): `fd` 0, 1 and 2 are the
/// process's standard streams, so a program can ask what its stdin or
/// stdout IS — a regular file (`kind` 0, its size), a pipe or a
/// terminal (`kind` 2). Before wolf-lang#512 those three numbers were indices
/// into this table and answered `io` whatever the descriptors were.
///
/// # Safety
///
/// `out` must address 8 writable bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __wolf_rt_fs_fstat(fd: i64, out: i64) -> i64 {
    os_error_clear();
    // wolf-lang#512 (#424): 0, 1 and 2 are the standard streams (`[os.fs.std]`).
    // The fd table is released before the list is minted: allocation
    // is the ambient region's business (`fs_read_chunk`'s order).
    let Some((md, disk)) = with_handle(fd, |f| (f.metadata(), is_disk(f))) else {
        return fs_code::IO;
    };
    let md = match md {
        Err(e) => return code_of(&e),
        Ok(m) => m,
    };
    // windows: a handle that is not a disk file is `kind` 2 whatever
    // the metadata calls it ([`is_disk`]).
    let kind = if md.is_file() && disk {
        0
    } else if md.is_dir() {
        1
    } else {
        2
    };
    let Ok(size) = i64::try_from(md.len()) else {
        return fs_code::IO;
    };
    let Some(ms) = md.modified().ok().and_then(unix_ms) else {
        return fs_code::IO;
    };
    let hdr = new_list(8);
    push_int(hdr, kind);
    push_int(hdr, size);
    push_int(hdr, ms);
    unsafe { write_word(out, hdr as i64) };
    fs_code::OK
}

// -------- wolf-lang#637: the full stat record, lstat, readlink, entries --
//
// wolf-lang#625 and #626 (`[os.fs.stat]`, `[os.fs.readlink]`,
// `[os.fs.readdir]`): `ls -l` needs what a link IS, not what it points
// at, and the rest of the host's stat — mode bits, link count, owner and
// group, blocks, the file's identity (#536) and its three or four times
// to the nanosecond. One host call per answer: `stat`/`lstat` is one
// `metadata`/`symlink_metadata`, the listing is one directory read with
// each entry's type taken from the entry where the host hands it over.

/// The `kind` words of the record (`[os.fs.stat]`). 0, 1 and 2 are
/// `fs_fstat`'s own (file, directory, anything else), so the record's
/// first three words read like `fs_fstat`'s answer; 3..7 split "anything
/// else" where the host can tell.
pub mod stat_kind {
    pub const FILE: i64 = 0;
    pub const DIR: i64 = 1;
    /// Anything the host does not name below — and, in a listing, an
    /// entry whose type the host did not hand over.
    pub const OTHER: i64 = 2;
    pub const LINK: i64 = 3;
    pub const FIFO: i64 = 4;
    pub const SOCKET: i64 = 5;
    pub const CHAR_DEVICE: i64 = 6;
    pub const BLOCK_DEVICE: i64 = 7;
}

/// The record's words, by index (`[os.fs.stat]`).
pub mod stat_word {
    pub const KIND: usize = 0;
    pub const SIZE: usize = 1;
    pub const MODIFIED_MS: usize = 2;
    /// Bit `i` set when word `i` was answered by the host; a word whose
    /// bit is clear is 0 and is the host's refusal, by name.
    pub const HAVE: usize = 3;
    pub const MODE: usize = 4;
    pub const NLINK: usize = 5;
    pub const UID: usize = 6;
    pub const GID: usize = 7;
    pub const BLOCKS: usize = 8;
    pub const DEV: usize = 9;
    pub const INO: usize = 10;
    pub const RDEV: usize = 11;
    pub const ATIME_S: usize = 12;
    pub const ATIME_NS: usize = 13;
    pub const MTIME_S: usize = 14;
    pub const MTIME_NS: usize = 15;
    pub const CTIME_S: usize = 16;
    pub const CTIME_NS: usize = 17;
    pub const BTIME_S: usize = 18;
    pub const BTIME_NS: usize = 19;
    /// The record's length.
    pub const WORDS: usize = 20;
}

/// The record's kind for a host file type.
fn stat_kind_of(ft: std::fs::FileType) -> i64 {
    if ft.is_symlink() {
        return stat_kind::LINK;
    }
    if ft.is_dir() {
        return stat_kind::DIR;
    }
    if ft.is_file() {
        return stat_kind::FILE;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileTypeExt as _;
        if ft.is_fifo() {
            return stat_kind::FIFO;
        }
        if ft.is_socket() {
            return stat_kind::SOCKET;
        }
        if ft.is_char_device() {
            return stat_kind::CHAR_DEVICE;
        }
        if ft.is_block_device() {
            return stat_kind::BLOCK_DEVICE;
        }
    }
    stat_kind::OTHER
}

/// A `SystemTime` as whole seconds from the Unix epoch (floored, so
/// negative before it) and nanoseconds `0..1_000_000_000` — POSIX's
/// `timespec`. `None` when the seconds do not fit an `i64`.
fn split_time(t: SystemTime) -> Option<(i64, i64)> {
    match t.duration_since(UNIX_EPOCH) {
        Ok(d) => Some((
            i64::try_from(d.as_secs()).ok()?,
            i64::from(d.subsec_nanos()),
        )),
        Err(before) => {
            let d = before.duration();
            let s = i64::try_from(d.as_secs()).ok()?;
            let ns = i64::from(d.subsec_nanos());
            if ns == 0 {
                Some((-s, 0))
            } else {
                Some((-s - 1, 1_000_000_000 - ns))
            }
        }
    }
}

/// The 20-word record for one metadata answer (`[os.fs.stat]`), or
/// `None` for the family's `io`: a size or a modification time outside
/// `i64` (`fs_size`'s and `fs_modified_ms`'s rule).
///
/// unix (linux, macOS, freebsd) answers every word from the one `stat`
/// the host made, the birth time where the host reports one (linux:
/// where `statx` carries it). windows answers the kind, size and the
/// access, modification and creation times, and refuses the rest by
/// name: their `have` bits stay clear.
#[cfg_attr(all(target_os = "linux", not(target_env = "gnu")), allow(dead_code))]
pub(crate) fn stat_record(md: &std::fs::Metadata) -> Option<[i64; stat_word::WORDS]> {
    use stat_word as w;
    let mut r = [0i64; w::WORDS];
    let mut have: i64 = 0;
    let mut set = |r: &mut [i64; w::WORDS], i: usize, v: i64| {
        r[i] = v;
        have |= 1 << i;
    };
    set(&mut r, w::KIND, stat_kind_of(md.file_type()));
    set(&mut r, w::SIZE, i64::try_from(md.len()).ok()?);
    set(
        &mut r,
        w::MODIFIED_MS,
        md.modified().ok().and_then(unix_ms)?,
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        set(&mut r, w::MODE, i64::from(md.mode() & 0o7777));
        // The host's unsigned words keep their 64 bits (a device or an
        // inode number is an identity to compare, never to order).
        set(&mut r, w::NLINK, md.nlink() as i64);
        set(&mut r, w::UID, i64::from(md.uid()));
        set(&mut r, w::GID, i64::from(md.gid()));
        set(&mut r, w::BLOCKS, md.blocks() as i64);
        set(&mut r, w::DEV, md.dev() as i64);
        set(&mut r, w::INO, md.ino() as i64);
        set(&mut r, w::RDEV, md.rdev() as i64);
        set(&mut r, w::ATIME_S, md.atime());
        set(&mut r, w::ATIME_NS, md.atime_nsec());
        set(&mut r, w::MTIME_S, md.mtime());
        set(&mut r, w::MTIME_NS, md.mtime_nsec());
        set(&mut r, w::CTIME_S, md.ctime());
        set(&mut r, w::CTIME_NS, md.ctime_nsec());
    }
    #[cfg(not(unix))]
    {
        if let Some((s, ns)) = md.accessed().ok().and_then(split_time) {
            set(&mut r, w::ATIME_S, s);
            set(&mut r, w::ATIME_NS, ns);
        }
        if let Some((s, ns)) = md.modified().ok().and_then(split_time) {
            set(&mut r, w::MTIME_S, s);
            set(&mut r, w::MTIME_NS, ns);
        }
    }
    if let Some((s, ns)) = md.created().ok().and_then(split_time) {
        set(&mut r, w::BTIME_S, s);
        set(&mut r, w::BTIME_NS, ns);
    }
    r[w::HAVE] = have | (1 << w::HAVE);
    Some(r)
}

/// [`stat_record`] of a path, a final link followed or not: one host call.
/// On linux the Rust library reads a birth time through glibc alone, so on
/// another C library the runtime's own `statx` reads the record.
#[cfg(all(target_os = "linux", not(target_env = "gnu")))]
pub(crate) fn path_record(
    path: &str,
    follow: bool,
) -> std::io::Result<Option<[i64; stat_word::WORDS]>> {
    let path = std::ffi::CString::new(path)?;
    crate::fs_at::stat_words(libc::AT_FDCWD, &path, follow).map(|w| crate::fs_at::record_of(&w))
}

/// [`stat_record`] of an open file: one host call, as [`path_record`]'s.
#[cfg(all(target_os = "linux", not(target_env = "gnu")))]
pub(crate) fn file_record(f: &std::fs::File) -> std::io::Result<Option<[i64; stat_word::WORDS]>> {
    crate::fs_at::file_words(f).map(|w| crate::fs_at::record_of(&w))
}

/// [`stat_record`] of a path, a final link followed or not: one host call.
#[cfg(not(all(target_os = "linux", not(target_env = "gnu"))))]
pub(crate) fn path_record(
    path: &str,
    follow: bool,
) -> std::io::Result<Option<[i64; stat_word::WORDS]>> {
    let md = if follow {
        std::fs::metadata(path)
    } else {
        std::fs::symlink_metadata(path)
    };
    md.map(|md| stat_record(&md))
}

/// [`stat_record`] of an open file: one host call.
#[cfg(not(all(target_os = "linux", not(target_env = "gnu"))))]
pub(crate) fn file_record(f: &std::fs::File) -> std::io::Result<Option<[i64; stat_word::WORDS]>> {
    f.metadata().map(|md| stat_record(&md))
}

/// `fs_stat(path)` (follow = 1) / `fs_lstat(path)` (follow = 0)
/// `-> List[int] ! {not_found, denied, io}` — the 20-word record
/// ([`stat_record`]) from ONE host call: `stat` follows a final symbolic
/// link, `lstat` answers the link itself (`kind` 3, its own size and
/// times). A dangling link is `not_found` to `fs_stat` and a record to
/// `fs_lstat`.
///
/// # Safety
///
/// A valid str pair; `out` must address 8 writable bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __wolf_rt_fs_stat_record(pp: i64, pl: i64, follow: i64, out: i64) -> i64 {
    os_error_clear();
    let path = unsafe { view(pp, pl) };
    let rec = match path_record(path, follow != 0) {
        Err(e) => return code_of(&e),
        Ok(Some(rec)) => rec,
        Ok(None) => return fs_code::IO,
    };
    let hdr = new_list(8);
    for w in rec {
        push_int(hdr, w);
    }
    unsafe { write_word(out, hdr as i64) };
    fs_code::OK
}

/// Whether a `readlink` failure says "this is not a link": `EINVAL` on
/// unix, `ERROR_NOT_A_REPARSE_POINT` (4390) on windows.
fn not_a_link(e: &std::io::Error) -> bool {
    e.kind() == std::io::ErrorKind::InvalidInput
        || (cfg!(windows) && e.raw_os_error() == Some(4390))
}

/// `fs_read_link(path) -> List[byte] ! {not_found, denied, invalid, io}`
/// (`[os.fs.readlink]`) — the link's target as the host stored it, its
/// bytes verbatim (a target is a name, and a name need not be UTF-8;
/// windows hands over WTF-8). A path that is not a link is `invalid`.
///
/// # Safety
///
/// A valid str pair; `out` must address 8 writable bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __wolf_rt_fs_read_link(pp: i64, pl: i64, out: i64) -> i64 {
    os_error_clear();
    let path = unsafe { view(pp, pl) };
    match std::fs::read_link(path) {
        Err(e) if not_a_link(&e) => {
            os_error_record(&e);
            fs_code::INVALID
        }
        Err(e) => code_of(&e),
        Ok(target) => {
            unsafe { write_bytes_list(out, target.as_os_str().as_encoded_bytes()) };
            fs_code::OK
        }
    }
}

/// `fs_read_dir_entries(path) -> List[List[byte]] ! {not_found, denied,
/// io}` (`[os.fs.readdir]`) — the directory's entries in the order the
/// host hands them over (no sort), without `.` and `..`; each entry one
/// `List[byte]`: byte 0 its kind ([`stat_kind`]; [`stat_kind::OTHER`]
/// when the host gives none), then the name's bytes verbatim. A name
/// that is not UTF-8 is listed like any other.
///
/// The kind is the entry's OWN (a link is `kind` 3, never its target's),
/// read from the directory entry where the host carries one (`d_type`);
/// where it carries none the host's `lstat` answers, which is std's
/// `DirEntry::file_type` posture; an entry that vanished between the read
/// and that question is [`stat_kind::OTHER`], not a failed listing.
///
/// # Safety
///
/// A valid str pair; `out` must address 8 writable bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __wolf_rt_fs_read_dir_entries(pp: i64, pl: i64, out: i64) -> i64 {
    os_error_clear();
    let path = unsafe { view(pp, pl) };
    let entries = match std::fs::read_dir(path) {
        Err(e) => return code_of(&e),
        Ok(rd) => rd,
    };
    let mut rows: Vec<Vec<u8>> = Vec::new();
    for entry in entries {
        let e = match entry {
            Err(e) => return code_of(&e),
            Ok(e) => e,
        };
        let kind = e.file_type().map_or(stat_kind::OTHER, stat_kind_of);
        let name = e.file_name();
        let bytes = name.as_encoded_bytes();
        let mut row = Vec::with_capacity(bytes.len() + 1);
        row.push(kind as u8);
        row.extend_from_slice(bytes);
        rows.push(row);
    }
    // The fd-free part done, the list is minted (allocation is the
    // ambient region's business).
    let hdr = new_list(8);
    for row in &rows {
        let inner = crate::list::from_bytes(row) as i64;
        crate::list::push_raw(hdr, (&raw const inner).cast(), 8);
    }
    unsafe { write_word(out, hdr as i64) };
    fs_code::OK
}

// ---------- wolf-lang#512: offsets and the standard streams (#426, #424) --

/// Descriptors 0, 1 and 2 — the standard streams the process was
/// started with — borrowed as a `File` for one call, never closed.
/// `None` is a host that hands the process no such stream (windows'
/// null std handle); a descriptor that is merely closed reaches the
/// host call and answers its error there (`EBADF`, the `io` row).
pub(crate) fn std_stream(fd: i64) -> Option<std::mem::ManuallyDrop<File>> {
    #[cfg(unix)]
    {
        use std::os::unix::io::FromRawFd as _;
        let n = i32::try_from(fd).ok().filter(|n| (0..3).contains(n))?;
        // SAFETY: 0..2 are integers the host defines, and the
        // `ManuallyDrop` means this borrow never closes the descriptor
        // whatever it names.
        Some(std::mem::ManuallyDrop::new(unsafe { File::from_raw_fd(n) }))
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::{AsRawHandle as _, FromRawHandle as _};
        let h = match fd {
            0 => std::io::stdin().as_raw_handle(),
            1 => std::io::stdout().as_raw_handle(),
            2 => std::io::stderr().as_raw_handle(),
            _ => return None,
        };
        if h.is_null() {
            return None;
        }
        // SAFETY: the process's own std handle, borrowed for one call;
        // the `ManuallyDrop` never closes it.
        Some(std::mem::ManuallyDrop::new(unsafe {
            File::from_raw_handle(h)
        }))
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = fd;
        None
    }
}

/// Run `f` on the file `fd` names — a standard stream for 0..2
/// ([`std_stream`]), the table's slot otherwise, held under the table
/// lock for the call. `None` is a closed or forged handle (`io`).
pub(crate) fn with_handle<R>(fd: i64, f: impl FnOnce(&File) -> R) -> Option<R> {
    if (0..FIRST_HANDLE as i64).contains(&fd) {
        let file = std_stream(fd)?;
        return Some(f(&file));
    }
    let files = FILES.lock().unwrap_or_else(|p| p.into_inner());
    let file = files.get(fd)?;
    Some(f(file))
}

// ------------- wolf-lang#627: bytes on the standard streams (wolf-lang#405) --
//
// `[os.fs.std]`: `fs_read`, `fs_read_chunk`, `fs_write` and
// `fs_write_chunk` serve 0, 1 and 2 as the descriptors themselves — the
// offset the process shares with whoever started it, a pipe, a socket or
// a terminal all accepted, nothing reopened. Never under the `FILES`
// lock: a read of a pipe parks, and the table is every other handle's.

/// Has `read_line` ever run? It reads through std's buffered stdin, which
/// may hold bytes past the line it answered; once it has, a byte read of
/// descriptor 0 goes through the same buffer so those bytes come first.
static STDIN_BUFFERED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Has `read_line` run, so that bytes of standard input may already be in
/// this process's buffer (`[os.proc.adopt.stream]`: 0 is not adopted then)?
#[cfg(unix)]
pub(crate) fn stdin_read_ahead() -> bool {
    STDIN_BUFFERED.load(std::sync::atomic::Ordering::Relaxed)
}

/// Is `fd` one of the three standard streams?
pub(crate) fn is_std(fd: i64) -> bool {
    (0..FIRST_HANDLE as i64).contains(&fd)
}

/// One read of at most `buf.len()` bytes from standard stream `fd`.
/// `None` is a stream the host does not hand the process (windows' null
/// std handle) — the implementation's `io`, with no host code. An
/// interrupted read is retried, never an `io`.
fn std_read(fd: i64, buf: &mut [u8]) -> Option<std::io::Result<usize>> {
    if fd == 0 && STDIN_BUFFERED.load(std::sync::atomic::Ordering::Relaxed) {
        return Some(std::io::stdin().lock().read(buf));
    }
    let f = std_stream(fd)?;
    let mut g: &File = &f;
    loop {
        match g.read(buf) {
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            r => return Some(r),
        }
    }
}

/// Write all of `bytes` to standard stream `fd`. 1 and 2 are written
/// under std's own stream lock — the lock `print` takes — after a flush,
/// so a write lands in program order with every `print` around it; the
/// bytes go to the descriptor itself, so a closed descriptor or a closed
/// pipe is the host's error (`EBADF`, `EPIPE`) and never a silent
/// success. `None` as [`std_read`].
fn std_write(fd: i64, bytes: &[u8]) -> Option<std::io::Result<()>> {
    let f = std_stream(fd)?;
    let mut g: &File = &f;
    Some(match fd {
        1 => {
            let mut lock = std::io::stdout().lock();
            let _ = lock.flush();
            g.write_all(bytes)
        }
        2 => {
            let _lock = std::io::stderr().lock();
            g.write_all(bytes)
        }
        _ => g.write_all(bytes),
    })
}

/// The code of a failed offset call: `unseekable` for `ESPIPE`
/// (`ErrorKind::NotSeekable`), `invalid` for an offset the host refuses
/// as out of range (`EINVAL`, a seek below zero), the family's mapping
/// otherwise.
fn seek_code(e: &std::io::Error) -> i64 {
    os_error_record(e);
    match e.kind() {
        std::io::ErrorKind::NotSeekable => fs_code::UNSEEKABLE,
        std::io::ErrorKind::InvalidInput => fs_code::INVALID,
        _ => code_of(e),
    }
}

/// Is `f` a disk file, by the host's own classification? unix: always
/// `true` here — `fstat`'s mode bits already tell a fifo, a socket or a
/// device from a regular file, and an offset call there answers the
/// host's `ESPIPE`. windows: `GetFileType` is `FILE_TYPE_DISK`. The
/// metadata std reads on windows does NOT tell: it calls an anonymous
/// pipe a regular file whose size is the bytes waiting in it, and a
/// seek on a pipe "succeeds" while a positional read consumes the pipe
/// (measured on the windows runner, wolf-lang CI run 37062798818, job
/// 111023227162: `fstat0 kind=0 size=19` with standard input a pipe).
#[cfg(windows)]
pub(crate) fn is_disk(f: &File) -> bool {
    use std::os::windows::io::AsRawHandle as _;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetFileType(h: *mut core::ffi::c_void) -> u32;
    }
    const FILE_TYPE_DISK: u32 = 1;
    // SAFETY: the handle is `f`'s, live for the duration of the call.
    unsafe { GetFileType(f.as_raw_handle()) == FILE_TYPE_DISK }
}

#[cfg(not(windows))]
pub(crate) fn is_disk(_f: &File) -> bool {
    true
}

/// windows has no `ESPIPE` on this path (a pipe or console handle's
/// file pointer is undefined, not refused), so an offset call there
/// asks first: anything that is not a disk file ([`is_disk`]) is
/// `unseekable`, by name. unix asks the host and maps its `ESPIPE`.
#[cfg(windows)]
fn windows_unseekable(f: &File) -> bool {
    !is_disk(f)
}

/// `fs_seek(fd, off, whence) -> int ! {invalid, io, unseekable}` —
/// move the handle's offset and answer the new one, from the start
/// (`[os.fs.seek]`). `whence` 0 is from the start, 1 from the current
/// offset, 2 from the end — POSIX's `SEEK_SET`/`SEEK_CUR`/`SEEK_END`,
/// one `lseek`. A `whence` outside the set is `invalid`, decided before
/// the host is touched; an offset that lands below zero is `invalid`
/// and the cursor does not move; past the end is legal and a read there
/// is `eof`. A pipe, fifo, socket or terminal is `unseekable`; a closed
/// or forged handle is `io`.
///
/// # Safety
///
/// `out` must address 8 writable bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __wolf_rt_fs_seek(fd: i64, off: i64, whence: i64, out: i64) -> i64 {
    os_error_clear();
    use std::io::{Seek as _, SeekFrom};
    let r = with_handle(fd, |f| {
        let to = match whence {
            0 => match u64::try_from(off) {
                Ok(o) => SeekFrom::Start(o),
                Err(_) => return Err(fs_code::INVALID),
            },
            1 => SeekFrom::Current(off),
            2 => SeekFrom::End(off),
            _ => return Err(fs_code::INVALID),
        };
        #[cfg(windows)]
        {
            if windows_unseekable(f) {
                return Err(fs_code::UNSEEKABLE);
            }
            // ERROR_NEGATIVE_SEEK's mapping is not pinned by std, so
            // the one refusal the clause names is decided here.
            let base = match to {
                SeekFrom::Start(_) => 0,
                SeekFrom::Current(_) => {
                    let mut g = f;
                    g.stream_position().map_err(|e| seek_code(&e))? as i128
                }
                SeekFrom::End(_) => f.metadata().map_err(|e| code_of(&e))?.len() as i128,
            };
            if !matches!(to, SeekFrom::Start(_)) && base + i128::from(off) < 0 {
                return Err(fs_code::INVALID);
            }
        }
        let mut g = f;
        g.seek(to).map_err(|e| seek_code(&e))
    });
    match r {
        None => fs_code::IO,
        Some(Err(code)) => code,
        Some(Ok(at)) => match i64::try_from(at) {
            Ok(at) => {
                unsafe { write_word(out, at) };
                fs_code::OK
            }
            Err(_) => fs_code::IO,
        },
    }
}

/// `fs_tell(fd) -> int ! {io, unseekable}` — the handle's offset from
/// the start, the cursor not moved (`[os.fs.tell]`; `lseek(fd, 0,
/// SEEK_CUR)`). Rows as [`__wolf_rt_fs_seek`]'s.
///
/// # Safety
///
/// `out` must address 8 writable bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __wolf_rt_fs_tell(fd: i64, out: i64) -> i64 {
    os_error_clear();
    use std::io::Seek as _;
    let r = with_handle(fd, |f| {
        #[cfg(windows)]
        {
            if windows_unseekable(f) {
                return Err(fs_code::UNSEEKABLE);
            }
        }
        // No `invalid` in this row: only `ESPIPE` is told apart.
        let mut g = f;
        g.stream_position().map_err(|e| match e.kind() {
            std::io::ErrorKind::NotSeekable => {
                os_error_record(&e);
                fs_code::UNSEEKABLE
            }
            _ => code_of(&e),
        })
    });
    match r {
        None => fs_code::IO,
        Some(Err(code)) => code,
        Some(Ok(at)) => match i64::try_from(at) {
            Ok(at) => {
                unsafe { write_word(out, at) };
                fs_code::OK
            }
            Err(_) => fs_code::IO,
        },
    }
}

/// One positional read of at most `buf.len()` bytes at `off`, the
/// handle's cursor untouched: `pread` on unix; on windows `seek_read`
/// moves the file pointer, so it is put back — under the table lock,
/// so no other hand sees the moved cursor. An interrupted read is
/// retried, never an `io`.
fn read_at(f: &File, buf: &mut [u8], off: u64) -> std::io::Result<usize> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileExt as _;
        loop {
            match f.read_at(buf, off) {
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                r => return r,
            }
        }
    }
    #[cfg(windows)]
    {
        use std::io::{Seek as _, SeekFrom};
        use std::os::windows::fs::FileExt as _;
        let mut g = f;
        let at = g.stream_position()?;
        let r = f.seek_read(buf, off);
        g.seek(SeekFrom::Start(at))?;
        r
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (f, buf, off);
        Err(std::io::Error::from(std::io::ErrorKind::Unsupported))
    }
}

/// `fs_read_at(fd, off, max) -> List[byte] ! {eof, invalid, io,
/// unseekable}` — `fs_read_chunk` at an offset, the handle's own
/// cursor left exactly where it was (`[os.fs.read_at]`). The order is
/// the family's: the handle first (closed or forged is `io`), then the
/// offset (below zero is `invalid`), then `max` (at or below zero is
/// the empty list), the 1 MiB clamp, and 0 bytes at a positive `max`
/// is `eof` — at or past the end. A pipe, fifo, socket or terminal is
/// `unseekable`.
///
/// # Safety
///
/// `out` must address 8 writable bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __wolf_rt_fs_read_at(fd: i64, off: i64, max: i64, out: i64) -> i64 {
    os_error_clear();
    // wolf-lang#649 (#635): the thread's reusable buffer, not a zeroed one; the
    // bytes are copied out after the fd table is released.
    with_read_buf(clamp(max), |buf| {
        let r = with_handle(fd, |f| {
            let Ok(off) = u64::try_from(off) else {
                return Err(fs_code::INVALID);
            };
            if max <= 0 {
                return Ok(0);
            }
            #[cfg(windows)]
            {
                if windows_unseekable(f) {
                    return Err(fs_code::UNSEEKABLE);
                }
            }
            match read_at(f, buf, off) {
                Err(e) => Err(seek_code(&e)),
                Ok(0) => Err(fs_code::EOF),
                Ok(n) => Ok(n),
            }
        });
        match r {
            None => fs_code::IO,
            Some(Err(code)) => code,
            Some(Ok(n)) => {
                unsafe { write_bytes_list(out, &buf[..n]) };
                fs_code::OK
            }
        }
    })
}

// ------------------------ wolf-lang#627: the kernel-side copy (wolf-lang#417) --
//
// `[os.fs.copy]`: `fs_copy_chunk(src, dst, max) -> int ! {eof, io}` is
// `fs_read_chunk` then `fs_write_chunk` fused — one transfer of at most
// `max` bytes from `src`'s offset to `dst`'s, both advancing — with the
// bytes kept out of the program, and out of user space where the host
// can. linux tries `copy_file_range`, `sendfile` and `splice` in that
// order, each refusal of the PAIRING (`EINVAL`, `EXDEV`, `EBADF` for an
// append handle, …) falling to the next and the last to the read/write
// loop; the rung a pair settled on is remembered for the next call on
// the same pair. Every other host is the read/write loop, by name.

/// One side of a copy: a standard stream borrowed for the call, or a
/// DUPLICATE of a table handle, so the copy (which may park on a pipe)
/// never runs under the `FILES` lock. A duplicate shares its original's
/// offset (`dup`; `DuplicateHandle`), so the original advances.
enum Side {
    Std(std::mem::ManuallyDrop<File>),
    Dup(File),
}

impl std::ops::Deref for Side {
    type Target = File;
    fn deref(&self) -> &File {
        match self {
            Side::Std(f) => f,
            Side::Dup(f) => f,
        }
    }
}

/// `fd` resolved for a copy: `Ok(None)` is a closed or forged handle (the
/// implementation's `io`), `Err` the host refusing the duplicate.
fn copy_side(fd: i64) -> std::io::Result<Option<Side>> {
    if is_std(fd) {
        return Ok(std_stream(fd).map(Side::Std));
    }
    let files = FILES.lock().unwrap_or_else(|p| p.into_inner());
    let Some(f) = files.get(fd) else {
        return Ok(None);
    };
    f.try_clone().map(|d| Some(Side::Dup(d)))
}

/// The most one call moves: under linux's per-call cap (`MAX_RW_COUNT`,
/// just below 2 GiB), so a large `max` is never the host's `EINVAL`.
const COPY_CLAMP: usize = 1 << 30;

/// The read/write loop's buffer: boreutils#4 swept `cat`'s read size and found
/// the knee at 256 KiB (wolf-lang#417's body).
const COPY_BUF_BYTES: usize = 256 << 10;

/// The read/write rung, the last on every host.
const RUNG_LOOP: u8 = 3;

thread_local! {
    /// The pair the last copy on this thread served, and the rung it
    /// settled on: a pair that refused `copy_file_range` once is not
    /// asked again on every chunk.
    static COPY_RUNG: core::cell::Cell<(i64, i64, u8)> =
        const { core::cell::Cell::new((-1, -1, 0)) };
    /// The read/write rung's buffer, reused (a fresh 256 KiB is an
    /// `mmap` and a fault per page on every call).
    static COPY_BUF: core::cell::RefCell<Vec<u8>> = const { core::cell::RefCell::new(Vec::new()) };
}

/// A transfer that failed: the host's error and how many bytes the sink
/// took before it (0 for every failure but the read/write rung's write).
type CopyFail = (std::io::Error, usize);

/// One read of at most `n` bytes from `s` and a write of all of it to
/// `d`: the rung every host has. Descriptor 0 reads through std's buffer
/// once `read_line` has run ([`STDIN_BUFFERED`]).
///
/// wolf-lang#896 (wolf-lang#642, `[os.fs.copy]`): a write that fails
/// after the read has answered bytes writes as many as the sink takes,
/// then puts the source back by the shortfall (a seek of `-(read -
/// written)` from its current offset), so the source stands exactly past
/// what was written and the next read meets the bytes again. A source
/// that cannot seek (a pipe, a terminal, descriptor 0 read ahead into
/// std's buffer) cannot be put back: the shortfall is lost there, as it
/// is for `fs_read_chunk` then a failed `fs_write_chunk`. The count
/// written travels beside the error.
fn copy_loop(src_fd: i64, s: &File, d: &File, n: usize) -> Result<usize, CopyFail> {
    use std::io::Seek as _;
    COPY_BUF.with(|b| {
        let mut buf = b.borrow_mut();
        if buf.len() < COPY_BUF_BYTES {
            buf.resize(COPY_BUF_BYTES, 0);
        }
        let want = &mut buf[..n.min(COPY_BUF_BYTES)];
        let buffered = src_fd == 0 && STDIN_BUFFERED.load(std::sync::atomic::Ordering::Relaxed);
        let k = if buffered {
            std::io::stdin().lock().read(want).map_err(|e| (e, 0))?
        } else {
            let mut g = s;
            loop {
                match g.read(want) {
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                    r => break r.map_err(|e| (e, 0))?,
                }
            }
        };
        let mut w = 0;
        let mut out = d;
        while w < k {
            let fail = match out.write(&want[w..k]) {
                Ok(0) => std::io::Error::from(std::io::ErrorKind::WriteZero),
                Ok(m) => {
                    w += m;
                    continue;
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => e,
            };
            if !buffered {
                let mut g = s;
                // Best effort: a source that cannot seek keeps its offset.
                let _ = g.seek(std::io::SeekFrom::Current(-((k - w) as i64)));
            }
            return Err((fail, w));
        }
        Ok(k)
    })
}

/// linux's kernel rungs: `copy_file_range` (0), `sendfile` (1),
/// `splice` (2). Each call moves bytes between the two offsets without
/// a user-space buffer, or reports that this PAIRING cannot be served
/// that way ([`Rung::Refused`]) before anything moved.
#[cfg(target_os = "linux")]
mod kernel {
    use std::fs::File;
    use std::os::fd::AsRawFd as _;

    pub(super) enum Rung {
        Moved(usize),
        Refused,
        Failed(std::io::Error),
    }

    /// The errors that say "not this way for this pair", never "the
    /// bytes could not be moved": a kind of file the call does not take
    /// (`EINVAL`: a pipe, a terminal, `/dev/null` for `copy_file_range`),
    /// two filesystems (`EXDEV`), an append handle (`EBADF` from
    /// `copy_file_range`, `EINVAL` from `sendfile`), a kernel without the
    /// call (`ENOSYS`, `EOPNOTSUPP`). A real closed handle refuses every
    /// rung and the read/write rung answers its `EBADF`.
    fn refusal(errno: i32) -> bool {
        matches!(
            errno,
            libc::EINVAL
                | libc::EXDEV
                | libc::ENOSYS
                | libc::EOPNOTSUPP
                | libc::EBADF
                | libc::ESPIPE
                | libc::ETXTBSY
                | libc::EPERM
                | libc::EOVERFLOW
                | libc::EISDIR
        )
    }

    pub(super) fn rung(level: u8, s: &File, d: &File, n: usize) -> Rung {
        let (si, di) = (s.as_raw_fd(), d.as_raw_fd());
        loop {
            // SAFETY: two live descriptors for the duration of the call,
            // null offset pointers (both files' own offsets move), `n`
            // below the per-call cap.
            let rc = unsafe {
                match level {
                    0 => libc::copy_file_range(
                        si,
                        core::ptr::null_mut(),
                        di,
                        core::ptr::null_mut(),
                        n,
                        0,
                    ),
                    1 => libc::sendfile(di, si, core::ptr::null_mut(), n),
                    _ => libc::splice(
                        si,
                        core::ptr::null_mut(),
                        di,
                        core::ptr::null_mut(),
                        n,
                        libc::SPLICE_F_MOVE,
                    ),
                }
            };
            if rc >= 0 {
                return Rung::Moved(rc as usize);
            }
            let e = std::io::Error::last_os_error();
            match e.raw_os_error() {
                Some(libc::EINTR) => {}
                Some(c) if refusal(c) => return Rung::Refused,
                _ => return Rung::Failed(e),
            }
        }
    }
}

/// One transfer of at most `n` bytes (`n > 0`). A write to 1 or 2 holds
/// std's stream lock after a flush, as [`std_write`] does, so the copy
/// lands in program order with `print`.
fn copy_once(src_fd: i64, dst_fd: i64, s: &File, d: &File, n: usize) -> Result<usize, CopyFail> {
    let _out = (dst_fd == 1).then(|| {
        let mut l = std::io::stdout().lock();
        let _ = l.flush();
        l
    });
    let _err = (dst_fd == 2).then(|| std::io::stderr().lock());
    #[cfg(target_os = "linux")]
    {
        let buffered = src_fd == 0 && STDIN_BUFFERED.load(std::sync::atomic::Ordering::Relaxed);
        let (ps, pd, cached) = COPY_RUNG.with(core::cell::Cell::get);
        let mut level = if buffered {
            RUNG_LOOP
        } else if (ps, pd) == (src_fd, dst_fd) {
            cached
        } else {
            0
        };
        let remember = |level: u8| COPY_RUNG.with(|c| c.set((src_fd, dst_fd, level)));
        while level < RUNG_LOOP {
            match kernel::rung(level, s, d, n) {
                // A kernel rung's 0 is end of input for a regular file,
                // but a pseudo-file (`/proc`, sysfs) can report it with
                // bytes still to read; the read/write rung confirms, and
                // a pair that turns out to lie stays on that rung.
                kernel::Rung::Moved(0) => {
                    let k = copy_loop(src_fd, s, d, n)?;
                    remember(if k > 0 { RUNG_LOOP } else { level });
                    return Ok(k);
                }
                kernel::Rung::Moved(k) => {
                    remember(level);
                    return Ok(k);
                }
                kernel::Rung::Refused => level += 1,
                // A kernel rung that fails moved nothing.
                kernel::Rung::Failed(e) => return Err((e, 0)),
            }
        }
        remember(RUNG_LOOP);
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (dst_fd, &COPY_RUNG, RUNG_LOOP);
    }
    copy_loop(src_fd, s, d, n)
}

/// `fs_copy_chunk(src, dst, max) -> int ! {eof, io}` (`[os.fs.copy]`):
/// the bytes moved, through `out`. The order is the family's: both
/// handles first (closed or forged is `io`; 0, 1 and 2 are the standard
/// streams), then `max` (at or below zero answers 0 without the host),
/// the 1 GiB clamp, and zero bytes moved at a positive `max` is `eof`.
/// On `io` (wolf-lang#896, wolf-lang#642) `out` holds the bytes the sink took
/// before the failure — 0 unless the read/write rung's write failed part
/// way — and the source stands exactly past them ([`copy_loop`]).
///
/// # Safety
///
/// `out` must address 8 writable bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __wolf_rt_fs_copy_chunk(src: i64, dst: i64, max: i64, out: i64) -> i64 {
    let r = unsafe { fs_copy_chunk_waits(src, dst, max, out) };
    // SAFETY: the shim's last step; the body's locals are dropped.
    unsafe { crate::leave_if_killed() };
    r
}

/// [`__wolf_rt_fs_copy_chunk`]'s body. It may wait for the host, so a killed task
/// leaves in the shim, not here (wolf-lang#1641).
unsafe fn fs_copy_chunk_waits(src: i64, dst: i64, max: i64, out: i64) -> i64 {
    os_error_clear();
    let s = match copy_side(src) {
        Err(e) => return code_of(&e),
        Ok(None) => return fs_code::IO,
        Ok(Some(s)) => s,
    };
    let d = match copy_side(dst) {
        Err(e) => return code_of(&e),
        Ok(None) => return fs_code::IO,
        Ok(Some(d)) => d,
    };
    if max <= 0 {
        unsafe { write_word(out, 0) };
        return fs_code::OK;
    }
    let n = (max as u64).min(COPY_CLAMP as u64) as usize;
    match copy_once(src, dst, &s, &d, n) {
        // wolf-lang#896 (#642): the count the sink took rides `out` beside the
        // `io`; the program reads it as the source offset's advance.
        Err((e, wrote)) => {
            unsafe { write_word(out, wrote as i64) };
            code_of(&e)
        }
        Ok(0) => fs_code::EOF,
        Ok(k) => {
            unsafe { write_word(out, k as i64) };
            fs_code::OK
        }
    }
}

// ------------------------------------ `17ba766`: rename (wolf-lang#51) --

/// `fs_rename(from, to) -> () ! {not_found, denied, cross_device,
/// exists, io}` — move a file or directory within a filesystem, in
/// one operation, WITHOUT reading its contents. This is what
/// `std.fs.move_file` was emulating with copy-then-remove.
///
/// # It does not promise atomicity, and the missing name is the point
///
/// POSIX `rename(2)` replaces an existing destination atomically.
/// Windows does not offer that guarantee: `MoveFileEx` with
/// `MOVEFILE_REPLACE_EXISTING` is documented to replace, not to
/// replace atomically, and it fails outright against a destination
/// another process holds open without delete sharing. So "rename over
/// a live file and readers see one version or the other" is a promise
/// that cannot be kept on a tier-1 target — and per the platform rule,
/// a promise that cannot be kept portably does not get a `#[cfg]` that
/// keeps it on two targets out of three.
///
/// The consequence is a NAME that is absent: there is no
/// `fs_rename_atomic`, and this one claims only the effect. The
/// atomically-promisable primitive the language does offer is
/// [`fs_mode::CREATE_NEW`] — exclusive creation wins or loses
/// atomically everywhere — which is the right base for lock files and
/// unique temp names.
///
/// `cross_device` is the one universal divergence from "the move
/// works": `EXDEV` on unix, `ERROR_NOT_SAME_DEVICE` on windows. It is
/// a declared row precisely so a caller can fall back to
/// `read_bytes` + `write_bytes` + `remove` — which, as of this sprint,
/// is a real fallback for binary files and not a text operation
/// wearing a disguise.
///
/// The other place the platforms part company is a rename ONTO an
/// existing DIRECTORY: unix replaces an empty one and refuses a
/// non-empty one, windows refuses both. That is why `exists` is in
/// the row — the divergence surfaces as a tag a caller can handle,
/// which is the rule (a platform difference becomes a row, never a
/// silent difference in what the call did).
///
/// # Safety
///
/// Two valid str pairs.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __wolf_rt_fs_rename(fp: i64, fl: i64, tp: i64, tl: i64) -> i64 {
    os_error_clear();
    let (from, to) = unsafe { (view(fp, fl), view(tp, tl)) };
    match std::fs::rename(from, to) {
        Err(e) => code_of(&e),
        Ok(()) => fs_code::OK,
    }
}

/// `read_line() -> str ! {eof}` — one line from real stdin, `\n`
/// consumed, one trailing `\r` stripped (the checked lane's CRLF
/// handling); end of input is the `eof` tag.
///
/// # Safety
///
/// `out` must address 16 writable bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __wolf_rt_read_line(out: i64) -> i64 {
    let r = unsafe { read_line_waits(out) };
    // SAFETY: the shim's last step; the body's locals are dropped.
    unsafe { crate::leave_if_killed() };
    r
}

/// [`__wolf_rt_read_line`]'s body. It may wait for the host, so a killed task
/// leaves in the shim, not here (wolf-lang#1641).
unsafe fn read_line_waits(out: i64) -> i64 {
    os_error_clear();
    let mut line = Vec::new();
    let stdin = std::io::stdin();
    // wolf-lang#627 (#405): from here on std's buffer may hold bytes past the
    // line, so a byte read of descriptor 0 drains it first.
    STDIN_BUFFERED.store(true, std::sync::atomic::Ordering::Relaxed);
    match stdin.lock().read_until(b'\n', &mut line) {
        Err(e) => {
            os_error_record(&e);
            fs_code::IO
        }
        Ok(0) => fs_code::EOF,
        Ok(_) => {
            if line.last() == Some(&b'\n') {
                line.pop();
            }
            if line.last() == Some(&b'\r') {
                line.pop();
            }
            unsafe { write_text(out, line) }
        }
    }
}

// ------------------------ the table's half of a child's descriptors --

/// `[os.proc.pipe]`: put an already-open `File` in the table
/// and answer its handle — the first is 3, as for an open. A pipe's
/// two ends enter the table this way, so every handle call (`fs_read`,
/// `fs_write`, the chunks, `fs_fstat`, `fs_close`) serves them.
pub(crate) fn mint_file(f: File) -> i64 {
    FILES.lock().unwrap_or_else(|p| p.into_inner()).insert(f)
}

/// `[os.proc.fds]`: a descriptor of this process's own for the
/// file `fd` names, held by the caller for as long as a spawn needs
/// it: a duplicate (close-on-exec, as every runtime descriptor is), so
/// a handle closed by another task while the child is being made can
/// never let its number be reused under the map. 0..2 duplicate the
/// standard streams. `None` is a closed or forged handle (`io`).
pub(crate) fn dup_of(fd: i64) -> Option<File> {
    with_handle(fd, |f| f.try_clone().ok()).flatten()
}

/// `[os.fs.isatty]`: whether the file `fd` names is a terminal;
/// `None` is a closed or forged handle (`io`).
pub(crate) fn is_terminal(fd: i64) -> Option<bool> {
    use std::io::IsTerminal as _;
    with_handle(fd, |f| f.is_terminal())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pair_of(s: &str) -> (i64, i64) {
        (s.as_ptr() as i64, s.len() as i64)
    }

    #[test]
    fn roundtrip_and_rows() {
        let dir = std::env::temp_dir().join(format!("wolf-rt-fs-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("roundtrip.tmp");
        let path_s = path.display().to_string();
        let (pp, pl) = pair_of(&path_s);
        let (cp, cl) = pair_of("three wolves\n");
        let mut out = [0i64; 2];
        let o = out.as_mut_ptr() as i64;
        unsafe {
            assert_eq!(__wolf_rt_fs_write_text(pp, pl, cp, cl), fs_code::OK);
            assert_eq!(__wolf_rt_fs_exists(pp, pl), 1);
            assert_eq!(__wolf_rt_fs_read_text(pp, pl, o), fs_code::OK);
            assert_eq!(view(out[0], out[1]), "three wolves\n");
            assert_eq!(__wolf_rt_fs_remove(pp, pl), fs_code::OK);
            assert_eq!(__wolf_rt_fs_exists(pp, pl), 0);
            // A missing file is the not_found code, never a trap.
            assert_eq!(__wolf_rt_fs_read_text(pp, pl, o), fs_code::NOT_FOUND);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `[os.fs.remove]` (wolf-lang#399, wolf-lang#365): `fs_remove` on a
    /// DIRECTORY is refused with a row and removes nothing, and WHICH
    /// row is the host's error kind through `code_of` — pinned here per
    /// host, because the corpus witness (`fs/remove_dir_refused.lu`)
    /// can only pin the refusal. A host that stops delegating to its
    /// `unlink`/`DeleteFileW` answer reds here by name.
    #[test]
    fn remove_on_a_directory_is_the_hosts_row() {
        let dir = std::env::temp_dir().join(format!("wolf-rt-fs-rmdir-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let dir_s = dir.display().to_string();
        let (pp, pl) = pair_of(&dir_s);
        let row = unsafe { __wolf_rt_fs_remove(pp, pl) };
        assert!(dir.is_dir(), "fs_remove must not remove a directory");
        #[cfg(target_os = "linux")]
        assert_eq!(
            row,
            fs_code::IO,
            "linux: unlink(2) on a directory is EISDIR -> io"
        );
        #[cfg(target_os = "macos")]
        assert_eq!(
            row,
            fs_code::DENIED,
            "macOS: unlink(2) on a directory is EPERM -> denied"
        );
        #[cfg(windows)]
        assert_eq!(
            row,
            fs_code::DENIED,
            "windows: DeleteFileW on a directory is access-denied -> denied"
        );
        assert_ne!(row, fs_code::OK);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn fd_table_matches_the_checked_shape() {
        let dir = std::env::temp_dir().join(format!("wolf-rt-fd-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("fd.tmp");
        let path_s = path.display().to_string();
        let (pp, pl) = pair_of(&path_s);
        let mut out = [0i64; 2];
        let o = out.as_mut_ptr() as i64;
        unsafe {
            let fd = __wolf_rt_fs_open(pp, pl, 1);
            assert!(fd >= 0);
            let (sp, sl) = pair_of("pack");
            assert_eq!(__wolf_rt_fs_write(fd, sp, sl), fs_code::OK);
            assert_eq!(__wolf_rt_fs_close(fd), fs_code::OK);
            assert_eq!(__wolf_rt_fs_close(fd), fs_code::IO); // double close
            let fd2 = __wolf_rt_fs_open(pp, pl, 0);
            assert!(fd2 > fd); // never reused
            assert_eq!(__wolf_rt_fs_read(fd2, 1024, o), fs_code::OK);
            assert_eq!(view(out[0], out[1]), "pack");
            assert_eq!(__wolf_rt_fs_read(fd2, 1024, o), fs_code::EOF);
            assert_eq!(__wolf_rt_fs_close(fd2), fs_code::OK);
            // A forged fd is io, never a trap.
            assert_eq!(__wolf_rt_fs_write(9999, sp, sl), fs_code::IO);
            assert_eq!(__wolf_rt_fs_remove(pp, pl), fs_code::OK);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ------------------------------------------------------ `17ba766` --

    fn scratch(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "wolf-rt-s90-{name}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// The octets of a `List[byte]` read back one at a time through the
    /// caller-slot entry — the compiled lanes' `b[i]` shape, so the
    /// exact-capacity mint is checked against the ordinary read path.
    fn list_u8(hdr: i64) -> Vec<u8> {
        let n = unsafe { crate::list::__wolf_rt_list_len(hdr) };
        (0..n)
            .map(|i| {
                let mut cell = [0u8; 1];
                let rc = unsafe {
                    crate::list::__wolf_rt_list32_read(hdr, i, 1, cell.as_mut_ptr() as i64)
                };
                assert_eq!(rc, 1);
                cell[0]
            })
            .collect()
    }

    fn list_str(hdr: i64) -> Vec<String> {
        let n = unsafe { crate::list::__wolf_rt_list_len(hdr) };
        (0..n)
            .map(|i| {
                let mut pair = [0i64; 2];
                let rc = unsafe {
                    crate::list::__wolf_rt_list32_read(hdr, i, 16, pair.as_mut_ptr() as i64)
                };
                assert_eq!(rc, 1);
                unsafe { view(pair[0], pair[1]).to_string() }
            })
            .collect()
    }

    /// A list of bytes, the shape a compiled `List[byte]` argument has.
    /// A `List[byte]` of the given octets — pushed one at a time, the
    /// shape compiled code builds (`from_bytes` is the producers'
    /// shape; a consumer must take both).
    fn bytes_list(bs: &[u8]) -> i64 {
        let hdr = crate::list::new_list(1);
        for b in bs {
            crate::list::push_raw(hdr, core::ptr::from_ref(b), 1);
        }
        hdr as i64
    }

    /// A `List[int]` — the WRONG width for a byte consumer (wolf-lang#236): the
    /// one `invalid` a direct FFI caller can still earn.
    fn int_list(bs: &[i64]) -> i64 {
        let hdr = crate::list::new_list(8);
        for &b in bs {
            crate::list::push_int(hdr, b);
        }
        hdr as i64
    }

    /// #52: append mode adds, it does not rewrite. A lone `0x80` in
    /// the file proves the append never decoded what was already
    /// there — the exact complaint the issue makes.
    #[test]
    fn append_mode_appends_without_reading() {
        let dir = scratch("append");
        let path = dir.join("log.bin");
        std::fs::write(&path, [0x80u8]).unwrap();
        let p = path.display().to_string();
        let (pp, pl) = pair_of(&p);
        unsafe {
            let fd = __wolf_rt_fs_open(pp, pl, fs_mode::APPEND);
            assert!(fd >= 0);
            let (sp, sl) = pair_of("tail");
            assert_eq!(__wolf_rt_fs_write(fd, sp, sl), fs_code::OK);
            assert_eq!(__wolf_rt_fs_close(fd), fs_code::OK);
        }
        assert_eq!(std::fs::read(&path).unwrap(), b"\x80tail");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn modes_cover_read_write_append_rw_and_exclusive() {
        let dir = scratch("modes");
        let path = dir.join("m.txt");
        let p = path.display().to_string();
        let (pp, pl) = pair_of(&p);
        unsafe {
            // READ on a missing file is not_found, not a create.
            assert_eq!(
                __wolf_rt_fs_open(pp, pl, fs_mode::READ),
                -fs_code::NOT_FOUND
            );
            // CREATE_NEW wins once, then loses with `exists`.
            let fd = __wolf_rt_fs_open(pp, pl, fs_mode::CREATE_NEW);
            assert!(fd >= 0);
            assert_eq!(__wolf_rt_fs_close(fd), fs_code::OK);
            assert_eq!(
                __wolf_rt_fs_open(pp, pl, fs_mode::CREATE_NEW),
                -fs_code::EXISTS
            );
            // WRITE truncates; READ_WRITE does not.
            let fd = __wolf_rt_fs_open(pp, pl, fs_mode::WRITE);
            let (sp, sl) = pair_of("abcd");
            assert_eq!(__wolf_rt_fs_write(fd, sp, sl), fs_code::OK);
            assert_eq!(__wolf_rt_fs_close(fd), fs_code::OK);
            let fd = __wolf_rt_fs_open(pp, pl, fs_mode::READ_WRITE);
            assert!(fd >= 0);
            assert_eq!(__wolf_rt_fs_close(fd), fs_code::OK);
            assert_eq!(std::fs::read(&path).unwrap(), b"abcd");
            // An unknown mode never touches the filesystem.
            assert_eq!(__wolf_rt_fs_open(pp, pl, 99), -fs_code::INVALID);
            assert_eq!(__wolf_rt_fs_open(pp, pl, -1), -fs_code::INVALID);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// #51: byte io is not text io. The witness is a file whose
    /// contents no text reader can hold.
    #[test]
    fn byte_io_carries_a_lone_0x80() {
        let dir = scratch("bytes");
        let path = dir.join("bin.dat");
        let p = path.display().to_string();
        let (pp, pl) = pair_of(&p);
        let mut out = [0i64; 1];
        let o = out.as_mut_ptr() as i64;
        unsafe {
            let src = bytes_list(&[0x80, 0, 0xff, 0x41]);
            assert_eq!(__wolf_rt_fs_write_bytes(pp, pl, src), fs_code::OK);
            // The text reader refuses what the byte reader carries.
            let mut text = [0i64; 2];
            assert_eq!(
                __wolf_rt_fs_read_text(pp, pl, text.as_mut_ptr() as i64),
                fs_code::UTF8
            );
            assert_eq!(__wolf_rt_fs_read_bytes(pp, pl, o), fs_code::OK);
            assert_eq!(list_u8(out[0]), vec![0x80, 0, 0xff, 0x41]);
            // Chunked, over a handle, at a boundary that would have
            // split a code point for `fs_read`.
            let fd = __wolf_rt_fs_open(pp, pl, fs_mode::READ);
            assert_eq!(__wolf_rt_fs_read_chunk(fd, 1, o), fs_code::OK);
            assert_eq!(list_u8(out[0]), vec![0x80]);
            assert_eq!(__wolf_rt_fs_read_chunk(fd, 8, o), fs_code::OK);
            assert_eq!(list_u8(out[0]), vec![0, 0xff, 0x41]);
            assert_eq!(__wolf_rt_fs_read_chunk(fd, 8, o), fs_code::EOF);
            assert_eq!(__wolf_rt_fs_close(fd), fs_code::OK);
            // Not-a-byte-list is `invalid`, on both entry points: since
            // wolf-lang#236 the consumers take `List[byte]`, so the one shape an
            // FFI caller can still get wrong is the element width.
            assert_eq!(
                __wolf_rt_fs_write_bytes(pp, pl, int_list(&[256])),
                fs_code::INVALID
            );
            let fd = __wolf_rt_fs_open(pp, pl, fs_mode::APPEND);
            assert_eq!(
                __wolf_rt_fs_write_chunk(fd, int_list(&[0x2e])),
                fs_code::INVALID
            );
            assert_eq!(
                __wolf_rt_fs_write_chunk(fd, bytes_list(&[0x2e])),
                fs_code::OK
            );
            assert_eq!(__wolf_rt_fs_close(fd), fs_code::OK);
            // The refused write left the file alone; the accepted one
            // appended one byte.
            assert_eq!(__wolf_rt_fs_read_bytes(pp, pl, o), fs_code::OK);
            assert_eq!(list_u8(out[0]), vec![0x80, 0, 0xff, 0x41, 0x2e]);
            // A forged fd is io, never a trap — the `5be3dd2` rule holds.
            assert_eq!(__wolf_rt_fs_read_chunk(9999, 8, o), fs_code::IO);
            assert_eq!(
                __wolf_rt_fs_write_chunk(9999, bytes_list(&[1])),
                fs_code::IO
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The sorting DECISION, asserted: entries come back byte-ordered
    /// whatever order the filesystem hands them over in. Created out
    /// of order on purpose.
    #[test]
    fn read_dir_is_sorted_and_names_only() {
        let dir = scratch("readdir");
        for n in ["zebra.txt", "alpha.txt", "Mid.txt", "beta"] {
            std::fs::write(dir.join(n), b"x").unwrap();
        }
        std::fs::create_dir(dir.join("sub")).unwrap();
        let p = dir.display().to_string();
        let (pp, pl) = pair_of(&p);
        let mut out = [0i64; 1];
        unsafe {
            assert_eq!(
                __wolf_rt_fs_read_dir(pp, pl, out.as_mut_ptr() as i64),
                fs_code::OK
            );
        }
        // Byte order: uppercase before lowercase, no `.`/`..`, names
        // rather than paths.
        assert_eq!(
            list_str(out[0]),
            vec!["Mid.txt", "alpha.txt", "beta", "sub", "zebra.txt"]
        );
        let missing = dir.join("nope");
        let m = missing.display().to_string();
        let (mp, ml) = pair_of(&m);
        assert_eq!(
            unsafe { __wolf_rt_fs_read_dir(mp, ml, out.as_mut_ptr() as i64) },
            fs_code::NOT_FOUND
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// wolf-lang#269 (#261): the stat on an open handle — three words off one
    /// `metadata()`, agreeing with the path stat; a closed and a
    /// forged handle are `io`; a directory handle is kind 1 where the
    /// host opens directories (unix).
    #[test]
    fn fstat_reads_the_open_handle() {
        let dir = scratch("fstat");
        let f = dir.join("f.bin");
        std::fs::write(&f, b"12345").unwrap();
        let fs_ = f.display().to_string();
        let (fp, fl) = pair_of(&fs_);
        let mut out = [0i64; 1];
        let o = out.as_mut_ptr() as i64;
        unsafe {
            let fd = __wolf_rt_fs_open(fp, fl, fs_mode::READ);
            assert!(fd >= 0);
            assert_eq!(__wolf_rt_fs_fstat(fd, o), fs_code::OK);
            let st = crate::list::i64_elems(out[0])
                .expect("a List[int]")
                .to_vec();
            assert_eq!(st.len(), 3);
            assert_eq!(st[0], 0, "kind: a regular file");
            assert_eq!(st[1], 5, "size");
            assert_eq!(__wolf_rt_fs_stat(fp, fl, 1, o), fs_code::OK);
            assert_eq!(st[2], out[0], "mtime agrees with the path stat");
            assert_eq!(__wolf_rt_fs_close(fd), fs_code::OK);
            assert_eq!(__wolf_rt_fs_fstat(fd, o), fs_code::IO, "closed");
            assert_eq!(__wolf_rt_fs_fstat(1 << 40, o), fs_code::IO, "forged");
            assert_eq!(__wolf_rt_fs_fstat(-1, o), fs_code::IO, "negative");
            if cfg!(unix) {
                let d = dir.display().to_string();
                let (dp, dl) = pair_of(&d);
                let dfd = __wolf_rt_fs_open(dp, dl, fs_mode::READ);
                assert!(dfd >= 0, "unix opens a directory read-only");
                assert_eq!(__wolf_rt_fs_fstat(dfd, o), fs_code::OK);
                let st = crate::list::i64_elems(out[0])
                    .expect("a List[int]")
                    .to_vec();
                assert_eq!(st[0], 1, "kind: a directory");
                assert_eq!(__wolf_rt_fs_close(dfd), fs_code::OK);
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// wolf-lang#306 (#289, `[os.fs.open]`): mode 5 is mode 0 that cannot
    /// park. On a REGULAR file the two are indistinguishable — same
    /// handle, same bytes, same `fs_fstat` — and on a FIFO nobody
    /// writes, mode 5 answers a handle at once where mode 0 would
    /// park this test until the harness timed out. The fifo arm is
    /// the whole reason the mode exists (a file server handed a name
    /// under an operator-controlled root), and it is a crate test
    /// rather than a corpus witness because the language has no
    /// `mkfifo`: the witness that DOES run on every tier is
    /// `corpus/fs/open_nonblock.lu`.
    ///
    /// There is no assertion that mode 5 "did not block" — the
    /// assertion is the test finishing. That is the honest shape: a
    /// regression here hangs, which the gauntlet reports.
    #[test]
    fn read_nonblock_matches_read_on_a_file_and_never_parks_on_a_fifo() {
        let dir = scratch("nonblock");
        let f = dir.join("f.txt");
        std::fs::write(&f, b"12345").unwrap();
        let fs_ = f.display().to_string();
        let (fp, fl) = pair_of(&fs_);
        let mut out = [0i64; 2];
        let o = out.as_mut_ptr() as i64;
        unsafe {
            let fd = __wolf_rt_fs_open(fp, fl, fs_mode::READ_NONBLOCK);
            assert!(fd >= 0, "a regular file opens as it always did");
            assert_eq!(__wolf_rt_fs_read(fd, 16, o), fs_code::OK);
            assert_eq!(view(out[0], out[1]), "12345", "and reads the same bytes");
            assert_eq!(__wolf_rt_fs_fstat(fd, o), fs_code::OK);
            let st = crate::list::i64_elems(out[0])
                .expect("a List[int]")
                .to_vec();
            assert_eq!(st[0], 0, "kind: a regular file, classified off the handle");
            assert_eq!(st[1], 5, "size");
            assert_eq!(__wolf_rt_fs_close(fd), fs_code::OK);
            // A missing path is `not_found`, mode 0's row.
            let miss = dir.join("nope").display().to_string();
            let (mp, ml) = pair_of(&miss);
            assert_eq!(
                __wolf_rt_fs_open(mp, ml, fs_mode::READ_NONBLOCK),
                -fs_code::NOT_FOUND
            );
        }
        #[cfg(unix)]
        {
            let fifo = dir.join("pipe");
            let c = std::ffi::CString::new(fifo.display().to_string()).unwrap();
            // SAFETY: a NUL-terminated path in a scratch directory.
            let rc = unsafe { libc::mkfifo(c.as_ptr(), 0o600) };
            assert_eq!(rc, 0, "mkfifo");
            let fs2 = fifo.display().to_string();
            let (pp, pl) = pair_of(&fs2);
            unsafe {
                let fd = __wolf_rt_fs_open(pp, pl, fs_mode::READ_NONBLOCK);
                assert!(fd >= 0, "a writerless fifo answers a handle, at once");
                assert_eq!(__wolf_rt_fs_fstat(fd, o), fs_code::OK);
                let st = crate::list::i64_elems(out[0])
                    .expect("a List[int]")
                    .to_vec();
                assert_eq!(
                    st[0], 2,
                    "kind 2: NOT a regular file — what a server refuses on"
                );
                // The read a server would not make: with NO writer
                // POSIX answers end-of-file (`eof`, measured on both
                // unix hosts), and with a writer that has said
                // nothing the non-blocking read is `EAGAIN` (`io`).
                // Either way the hand comes back — which is the whole
                // claim.
                assert_eq!(__wolf_rt_fs_read(fd, 16, o), fs_code::EOF);
                assert_eq!(__wolf_rt_fs_close(fd), fs_code::OK);
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ----------------------------------------------------- wolf-lang#512 --

    /// wolf-lang#512 (#426, `[os.fs.seek]`, `[os.fs.tell]`, `[os.fs.read_at]`):
    /// the offset moved from each end, read back, and left alone by a
    /// positional read; `invalid`, `eof` and `io` where the clauses
    /// put them; the first handle above 2 (`[os.fs.std]`).
    #[test]
    fn seek_tell_and_read_at_on_a_file() {
        let dir = scratch("seek");
        let f = dir.join("f.txt");
        std::fs::write(&f, b"0123456789").unwrap();
        let fs_ = f.display().to_string();
        let (fp, fl) = pair_of(&fs_);
        let mut w = [0i64; 1];
        let o = w.as_mut_ptr() as i64;
        unsafe {
            let fd = __wolf_rt_fs_open(fp, fl, fs_mode::READ);
            assert!(fd >= FIRST_HANDLE as i64, "0..2 are the standard streams");
            assert_eq!(__wolf_rt_fs_read_chunk(fd, 3, o), fs_code::OK);
            assert_eq!(__wolf_rt_fs_tell(fd, o), fs_code::OK);
            assert_eq!(w[0], 3, "tell after a 3-byte read");
            assert_eq!(__wolf_rt_fs_seek(fd, 0, 2, o), fs_code::OK);
            assert_eq!(w[0], 10, "seek to the end answers the size");
            assert_eq!(__wolf_rt_fs_read_chunk(fd, 4, o), fs_code::EOF);
            assert_eq!(__wolf_rt_fs_seek(fd, -3, 2, o), fs_code::OK);
            assert_eq!(w[0], 7);
            assert_eq!(__wolf_rt_fs_read_chunk(fd, 16, o), fs_code::OK);
            assert_eq!(list_u8(w[0]), b"789");
            assert_eq!(__wolf_rt_fs_seek(fd, 2, 0, o), fs_code::OK);
            assert_eq!(__wolf_rt_fs_seek(fd, 3, 1, o), fs_code::OK);
            assert_eq!(w[0], 5, "whence 1 counts from the cursor");
            // The positional read: bytes at 1, the cursor still at 5.
            assert_eq!(__wolf_rt_fs_read_at(fd, 1, 2, o), fs_code::OK);
            assert_eq!(list_u8(w[0]), b"12");
            assert_eq!(__wolf_rt_fs_tell(fd, o), fs_code::OK);
            assert_eq!(w[0], 5, "read_at leaves the cursor alone");
            assert_eq!(__wolf_rt_fs_read_at(fd, 10, 4, o), fs_code::EOF);
            assert_eq!(__wolf_rt_fs_read_at(fd, 3, 0, o), fs_code::OK);
            assert_eq!(list_u8(w[0]), b"", "max 0 is the empty list");
            assert_eq!(__wolf_rt_fs_read_at(fd, -1, 4, o), fs_code::INVALID);
            // Past the end is legal; the read there is eof.
            assert_eq!(__wolf_rt_fs_seek(fd, 4, 2, o), fs_code::OK);
            assert_eq!(w[0], 14);
            assert_eq!(__wolf_rt_fs_read_chunk(fd, 4, o), fs_code::EOF);
            // `invalid`: a whence outside the set, a start below zero,
            // a result below zero — and the cursor does not move.
            assert_eq!(__wolf_rt_fs_seek(fd, 0, 3, o), fs_code::INVALID);
            assert_eq!(__wolf_rt_fs_seek(fd, -1, 0, o), fs_code::INVALID);
            assert_eq!(__wolf_rt_fs_seek(fd, -100, 1, o), fs_code::INVALID);
            assert_eq!(__wolf_rt_fs_tell(fd, o), fs_code::OK);
            assert_eq!(w[0], 14, "a refused seek moves nothing");
            assert_eq!(__wolf_rt_fs_close(fd), fs_code::OK);
            // Closed, forged and negative handles are `io`, handle first.
            for bad in [fd, 1 << 40, -1] {
                assert_eq!(__wolf_rt_fs_seek(bad, 0, 9, o), fs_code::IO);
                assert_eq!(__wolf_rt_fs_tell(bad, o), fs_code::IO);
                assert_eq!(__wolf_rt_fs_read_at(bad, -1, 4, o), fs_code::IO);
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// wolf-lang#512 (#426): a handle with no offset is `unseekable` — a fifo
    /// here (`ESPIPE`), opened with mode 5 so the open does not park.
    #[cfg(unix)]
    #[test]
    fn a_fifo_is_unseekable() {
        let dir = scratch("unseekable");
        let fifo = dir.join("pipe");
        let c = std::ffi::CString::new(fifo.display().to_string()).unwrap();
        // SAFETY: a NUL-terminated path in a scratch directory.
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0, "mkfifo");
        let fs_ = fifo.display().to_string();
        let (pp, pl) = pair_of(&fs_);
        let mut w = [0i64; 1];
        let o = w.as_mut_ptr() as i64;
        unsafe {
            let fd = __wolf_rt_fs_open(pp, pl, fs_mode::READ_NONBLOCK);
            assert!(fd >= FIRST_HANDLE as i64);
            assert_eq!(__wolf_rt_fs_seek(fd, 0, 2, o), fs_code::UNSEEKABLE);
            assert_eq!(__wolf_rt_fs_tell(fd, o), fs_code::UNSEEKABLE);
            assert_eq!(__wolf_rt_fs_read_at(fd, 0, 4, o), fs_code::UNSEEKABLE);
            // The order holds on a pipe too: `invalid` before the host.
            assert_eq!(__wolf_rt_fs_seek(fd, 0, 7, o), fs_code::INVALID);
            assert_eq!(__wolf_rt_fs_read_at(fd, -1, 4, o), fs_code::INVALID);
            assert_eq!(__wolf_rt_fs_close(fd), fs_code::OK);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// wolf-lang#512 (#424, `[os.fs.std]`): 0, 1 and 2 are never a file's
    /// handle — `fs_close` answers `io` there (the implementation never
    /// closes a standard stream) — and an fs_fstat of each answers
    /// SOMETHING other than the old table miss whenever the test runner
    /// gave the process that descriptor. Since wolf-lang#627 (#405) `fs_read` and
    /// `fs_write` SERVE the three (until then they answered `io`): a
    /// read of zero bytes and a write of none answer without touching
    /// the host, whatever the runner wired. What each one IS, and the
    /// bytes through them, are the driver gates' (`fs_std_lanes.rs`,
    /// `byte_surface_lanes.rs`, stdin a file and a pipe).
    #[test]
    fn the_standard_streams_are_not_table_slots() {
        let mut w = [0i64; 2];
        let o = w.as_mut_ptr() as i64;
        let (sp, sl) = pair_of("");
        unsafe {
            for fd in 0..3 {
                assert_eq!(__wolf_rt_fs_read(fd, 0, o), fs_code::OK, "read {fd}");
                assert_eq!(w[1], 0, "read {fd} answers the empty str");
                assert_eq!(__wolf_rt_fs_write(fd, sp, sl), fs_code::OK, "write {fd}");
                assert_eq!(__wolf_rt_fs_close(fd), fs_code::IO, "close {fd}");
            }
            #[cfg(unix)]
            {
                // stderr is open under every runner this suite meets.
                assert_eq!(__wolf_rt_fs_fstat(2, o), fs_code::OK, "fstat(2)");
                let st = crate::list::i64_elems(w[0]).expect("a List[int]");
                assert!((0..=2).contains(&st[0]), "a kind: {st:?}");
            }
        }
    }

    /// wolf-lang#1399 (`[os.fs.error]`): a close the host refuses is `io`
    /// with the host's number in `os_error()`. The test-only adapter
    /// stands in for `close(2)`: it closes the descriptor and answers
    /// `EIO`, the delayed write-back failure a network file system reports
    /// at close. The handle leaves the table either way, so a second close
    /// is the table's miss (`io`, no host number) and the host is never
    /// asked twice; a standard stream is never closed at all.
    #[cfg(unix)]
    #[test]
    fn a_close_the_host_refuses_is_io_with_its_number() {
        use std::cell::Cell;
        thread_local! {
            static CALLS: Cell<usize> = const { Cell::new(0) };
        }
        fn eio(fd: std::os::fd::RawFd) -> std::io::Result<()> {
            CALLS.with(|c| c.set(c.get() + 1));
            // SAFETY: the descriptor the table gave up, closed once, as
            // the host's close consumes it on every answer but EINTR.
            unsafe { libc::close(fd) };
            Err(std::io::Error::from_raw_os_error(libc::EIO))
        }
        let calls = || CALLS.with(Cell::get);
        let dir = scratch("close-eio");
        let path = dir.join("written").display().to_string();
        let (pp, pl) = pair_of(&path);
        let (sp, sl) = pair_of("bytes");
        unsafe {
            let fd = __wolf_rt_fs_open(pp, pl, fs_mode::WRITE);
            assert!(fd >= FIRST_HANDLE as i64, "open: {fd}");
            assert_eq!(__wolf_rt_fs_write(fd, sp, sl), fs_code::OK);
            close_adapter::set(Some(eio));
            let refused = (__wolf_rt_fs_close(fd), __wolf_rt_os_error(), calls());
            close_adapter::set(None);
            assert_eq!(
                refused,
                (fs_code::IO, i64::from(libc::EIO), 1),
                "(row, os_error, host closes) for a close the host refused with EIO"
            );
            close_adapter::set(Some(eio));
            let again = (__wolf_rt_fs_close(fd), __wolf_rt_os_error(), calls());
            close_adapter::set(None);
            assert_eq!(
                again,
                (fs_code::IO, 0, 1),
                "a second close: the table's miss, decided before the host"
            );
            close_adapter::set(Some(eio));
            let stream = (__wolf_rt_fs_close(1), __wolf_rt_os_error(), calls());
            close_adapter::set(None);
            assert_eq!(
                stream,
                (fs_code::IO, 0, 1),
                "a standard stream is never closed (`[os.fs.std]`)"
            );
        }
        assert_eq!(
            std::fs::read_to_string(&path).expect("the file"),
            "bytes",
            "the bytes written before the refused close"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// wolf-lang#1399: the clean close beside the refused one, with no
    /// adapter: `OK` and a word of 0, even right after a refused close
    /// left the host's number behind.
    #[cfg(unix)]
    #[test]
    fn a_clean_close_after_a_refused_one_is_ok_and_clears_the_word() {
        fn eio(fd: std::os::fd::RawFd) -> std::io::Result<()> {
            // SAFETY: as in the row above.
            unsafe { libc::close(fd) };
            Err(std::io::Error::from_raw_os_error(libc::EIO))
        }
        let dir = scratch("close-clean");
        let a = dir.join("a").display().to_string();
        let b = dir.join("b").display().to_string();
        let (ap, al) = pair_of(&a);
        let (bp, bl) = pair_of(&b);
        unsafe {
            let fa = __wolf_rt_fs_open(ap, al, fs_mode::WRITE);
            let fb = __wolf_rt_fs_open(bp, bl, fs_mode::WRITE);
            assert!(fa >= FIRST_HANDLE as i64 && fb > fa, "opens: {fa} {fb}");
            close_adapter::set(Some(eio));
            let _ = __wolf_rt_fs_close(fa);
            close_adapter::set(None);
            assert_eq!(
                (__wolf_rt_fs_close(fb), __wolf_rt_os_error()),
                (fs_code::OK, 0),
                "a clean close"
            );
            assert_eq!(__wolf_rt_fs_close(fb), fs_code::IO, "then a double close");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    thread_local! {
        /// The number the next refused closes answer, and how many were made.
        static REFUSAL: std::cell::Cell<(i32, usize)> = const { std::cell::Cell::new((0, 0)) };
    }

    /// `f`'s answer with every close on this thread made and then refused
    /// with `errno`: (code, `os_error()`, closes).
    #[cfg(unix)]
    fn refusing_closes(errno: i32, f: impl FnOnce() -> i64) -> (i64, i64, usize) {
        fn refuse(fd: std::os::fd::RawFd) -> std::io::Result<()> {
            let (errno, made) = REFUSAL.with(std::cell::Cell::get);
            REFUSAL.with(|c| c.set((errno, made + 1)));
            // SAFETY: the descriptor the runtime gave up, closed here once.
            unsafe { libc::close(fd) };
            Err(std::io::Error::from_raw_os_error(errno))
        }
        REFUSAL.with(|c| c.set((errno, 0)));
        close_adapter::set(Some(refuse));
        let code = f();
        close_adapter::set(None);
        let made = REFUSAL.with(std::cell::Cell::get).1;
        (code, __wolf_rt_os_error(), made)
    }

    /// A whole-file write the host refuses only at the close is `io` with the
    /// host's number, one that reads as `denied` elsewhere included: the file
    /// was open and written. The close is made once.
    #[cfg(unix)]
    #[test]
    fn a_write_answers_the_refused_close() {
        let dir = scratch("write-close");
        let path = dir.join("written").display().to_string();
        let (pp, pl) = pair_of(&path);
        let (sp, sl) = pair_of("bytes");
        let list = crate::list::from_bytes(b"bytes") as i64;
        for errno in [libc::EIO, libc::EDQUOT, libc::EACCES] {
            let want = (fs_code::IO, i64::from(errno), 1);
            let text =
                refusing_closes(errno, || unsafe { __wolf_rt_fs_write_text(pp, pl, sp, sl) });
            assert_eq!(text, want, "fs_write_text, a close refused with {errno}");
            let bytes =
                refusing_closes(errno, || unsafe { __wolf_rt_fs_write_bytes(pp, pl, list) });
            assert_eq!(bytes, want, "fs_write_bytes, a close refused with {errno}");
            assert_eq!(std::fs::read(&path).expect("the file"), b"bytes");
        }
        let clean = unsafe { __wolf_rt_fs_write_bytes(pp, pl, list) };
        assert_eq!((clean, __wolf_rt_os_error()), (fs_code::OK, 0));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The earlier refusal wins: `/dev/full` refuses the write, and the
    /// refused close after it changes neither the row nor the number. An open
    /// that was refused has nothing to close.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_refused_write_keeps_its_number_past_a_refused_close() {
        let (pp, pl) = pair_of("/dev/full");
        let (np, nl) = pair_of("no such directory/file");
        let list = crate::list::from_bytes(b"bytes") as i64;
        let full = (fs_code::IO, i64::from(libc::ENOSPC), 1);
        let none = (fs_code::NOT_FOUND, i64::from(libc::ENOENT), 0);
        let write = |p, l| {
            refusing_closes(libc::EIO, || unsafe {
                __wolf_rt_fs_write_bytes(p, l, list)
            })
        };
        assert_eq!(write(pp, pl), full);
        assert_eq!(write(np, nl), none);
    }

    #[test]
    fn dir_create_remove_and_metadata() {
        let dir = scratch("dirs");
        let deep = dir.join("a/b/c");
        let d = deep.display().to_string();
        let (dp, dl) = pair_of(&d);
        let one = dir.join("solo");
        let s = one.display().to_string();
        let (sp_, sl_) = pair_of(&s);
        let mut out = [0i64; 1];
        let o = out.as_mut_ptr() as i64;
        unsafe {
            // Single-level: a missing parent is not_found.
            assert_eq!(__wolf_rt_fs_create_dir(dp, dl, 0), fs_code::NOT_FOUND);
            assert_eq!(__wolf_rt_fs_create_dir(dp, dl, 1), fs_code::OK);
            // The recursive form is idempotent; the strict one is not.
            assert_eq!(__wolf_rt_fs_create_dir(dp, dl, 1), fs_code::OK);
            assert_eq!(__wolf_rt_fs_create_dir(dp, dl, 0), fs_code::EXISTS);
            assert_eq!(__wolf_rt_fs_create_dir(sp_, sl_, 0), fs_code::OK);
            // Metadata says WHAT exists.
            assert_eq!(__wolf_rt_fs_is(sp_, sl_, 0), 0); // is_file
            assert_eq!(__wolf_rt_fs_is(sp_, sl_, 1), 1); // is_dir
            let f = dir.join("f.bin");
            std::fs::write(&f, b"12345").unwrap();
            let fs_ = f.display().to_string();
            let (fp, fl) = pair_of(&fs_);
            assert_eq!(__wolf_rt_fs_is(fp, fl, 0), 1);
            assert_eq!(__wolf_rt_fs_is(fp, fl, 1), 0);
            assert_eq!(__wolf_rt_fs_stat(fp, fl, 0, o), fs_code::OK);
            assert_eq!(out[0], 5);
            assert_eq!(__wolf_rt_fs_stat(fp, fl, 1, o), fs_code::OK);
            // A file written just now is stamped within a decade of
            // now on any sane host — the assertion is unit sanity
            // (ms, not s, not ns), not clock precision.
            let now = crate::time::__wolf_rt_time_unix_ms();
            assert!(
                (out[0] - now).abs() < 315_360_000_000,
                "modified_ms {} vs now {now}",
                out[0]
            );
            // A missing path is the row, never a trap or a sentinel.
            let gone = dir.join("gone");
            let g = gone.display().to_string();
            let (gp, gl) = pair_of(&g);
            assert_eq!(__wolf_rt_fs_stat(gp, gl, 0, o), fs_code::NOT_FOUND);
            assert_eq!(__wolf_rt_fs_is(gp, gl, 0), 0);
            assert_eq!(__wolf_rt_fs_is(gp, gl, 1), 0);
            // Non-empty removal is io; recursive removal is the
            // inverse of create_dir_all.
            let ap = dir.join("a");
            let a = ap.display().to_string();
            let (app, apl) = pair_of(&a);
            assert_eq!(__wolf_rt_fs_remove_dir(app, apl, 0), fs_code::IO);
            assert_eq!(__wolf_rt_fs_remove_dir(app, apl, 1), fs_code::OK);
            assert_eq!(__wolf_rt_fs_remove_dir(app, apl, 1), fs_code::NOT_FOUND);
            assert_eq!(__wolf_rt_fs_remove_dir(sp_, sl_, 0), fs_code::OK);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rename_moves_without_reading() {
        let dir = scratch("rename");
        let from = dir.join("from.bin");
        // Contents no text path could carry: the move is not a copy
        // through a `str`.
        std::fs::write(&from, [0x80u8, 0xff]).unwrap();
        let to = dir.join("to.bin");
        let (f, t) = (from.display().to_string(), to.display().to_string());
        let (fp, fl) = pair_of(&f);
        let (tp, tl) = pair_of(&t);
        unsafe {
            assert_eq!(__wolf_rt_fs_rename(fp, fl, tp, tl), fs_code::OK);
        }
        assert!(!from.exists());
        assert_eq!(std::fs::read(&to).unwrap(), [0x80, 0xff]);
        // A missing source is the row.
        assert_eq!(
            unsafe { __wolf_rt_fs_rename(fp, fl, tp, tl) },
            fs_code::NOT_FOUND
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// wolf-lang#627 (#407, `[os.fs.error]`): the host's number for the last
    /// fallible call, 0 after a success and after a failure decided
    /// before the host; the text without std's suffix.
    #[test]
    fn os_error_is_the_last_calls_host_number() {
        let dir = scratch("os-error");
        let gone = dir.join("gone");
        let g = gone.display().to_string();
        let (gp, gl) = pair_of(&g);
        let mut out = [0i64; 2];
        let o = out.as_mut_ptr() as i64;
        unsafe {
            assert_eq!(__wolf_rt_fs_open(gp, gl, 0), -fs_code::NOT_FOUND);
            #[cfg(unix)]
            assert_eq!(__wolf_rt_os_error(), i64::from(libc::ENOENT));
            #[cfg(windows)]
            assert_eq!(__wolf_rt_os_error(), 2); // ERROR_FILE_NOT_FOUND
            // A total predicate leaves it; a forged handle clears it.
            assert_eq!(__wolf_rt_fs_exists(gp, gl), 0);
            assert_ne!(__wolf_rt_os_error(), 0);
            assert_eq!(__wolf_rt_fs_read_chunk(999_999, 4, o), fs_code::IO);
            assert_eq!(__wolf_rt_os_error(), 0);
            // A success clears it.
            assert_eq!(__wolf_rt_fs_open(gp, gl, 0), -fs_code::NOT_FOUND);
            let p = dir.join("here").display().to_string();
            let (pp, pl) = pair_of(&p);
            let fd = __wolf_rt_fs_open(pp, pl, 1);
            assert!(fd >= FIRST_HANDLE as i64);
            assert_eq!(__wolf_rt_os_error(), 0);
            assert_eq!(__wolf_rt_fs_close(fd), fs_code::OK);
            __wolf_rt_os_error_text(2, o);
            assert!(!view(out[0], out[1]).is_empty());
        }
        assert_eq!(os_error_text(0), "");
        assert_eq!(os_error_text(-4), "");
        #[cfg(unix)]
        assert_eq!(
            os_error_text(i64::from(libc::ENOSPC)),
            "No space left on device"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// wolf-lang#627 (#417, `[os.fs.copy]`): a file copied in chunks arrives
    /// whole, both offsets advance, `eof` at the end, `max` 0 is 0, and
    /// a forged handle is `io`.
    #[test]
    fn copy_chunk_moves_a_file() {
        let dir = scratch("copy-chunk");
        let a = dir.join("a").display().to_string();
        let b = dir.join("b").display().to_string();
        let bytes: Vec<u8> = (0..=255u8).cycle().take(300_000).collect();
        std::fs::write(&a, &bytes).unwrap();
        let (ap, al) = pair_of(&a);
        let (bp, bl) = pair_of(&b);
        let mut out = [0i64; 1];
        let o = out.as_mut_ptr() as i64;
        unsafe {
            let src = __wolf_rt_fs_open(ap, al, 0);
            let dst = __wolf_rt_fs_open(bp, bl, 1);
            let mut total = 0;
            loop {
                match __wolf_rt_fs_copy_chunk(src, dst, 100_000, o) {
                    fs_code::OK => {
                        assert!((1..=100_000).contains(&out[0]), "moved {}", out[0]);
                        total += out[0];
                    }
                    fs_code::EOF => break,
                    c => panic!("copy failed with code {c}"),
                }
            }
            assert_eq!(total, 300_000);
            assert_eq!(__wolf_rt_fs_copy_chunk(src, dst, 0, o), fs_code::OK);
            assert_eq!(out[0], 0);
            assert_eq!(__wolf_rt_fs_copy_chunk(999_999, dst, 4, o), fs_code::IO);
            assert_eq!(__wolf_rt_fs_copy_chunk(src, 999_999, 4, o), fs_code::IO);
            // The originals' offsets moved with their duplicates.
            assert_eq!(__wolf_rt_fs_tell(src, o), fs_code::OK);
            assert_eq!(out[0], 300_000);
            assert_eq!(__wolf_rt_fs_close(src), fs_code::OK);
            assert_eq!(__wolf_rt_fs_close(dst), fs_code::OK);
        }
        assert!(
            std::fs::read(&b).unwrap() == bytes,
            "the copy is byte-identical"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// wolf-lang#627 (#417): the rung each pairing settles on, on linux — a file
    /// to a file is `copy_file_range` (0), a pipe to a file is `splice`
    /// (2, after both earlier rungs refuse a pipe), and an append handle
    /// refuses all three kernel rungs and lands on the loop (3). The
    /// bytes arrive whatever the rung.
    #[cfg(target_os = "linux")]
    #[test]
    fn copy_chunk_settles_on_the_rung_the_pairing_allows() {
        use std::io::Write as _;
        use std::os::fd::FromRawFd as _;
        let dir = scratch("copy-rung");
        let a = dir.join("a").display().to_string();
        let b = dir.join("b").display().to_string();
        let c = dir.join("c").display().to_string();
        std::fs::write(&a, b"rung zero\n").unwrap();
        std::fs::write(&c, b"").unwrap();
        let (ap, al) = pair_of(&a);
        let (bp, bl) = pair_of(&b);
        let (cp, cl) = pair_of(&c);
        let mut out = [0i64; 1];
        let o = out.as_mut_ptr() as i64;
        let rung = || COPY_RUNG.with(core::cell::Cell::get).2;
        unsafe {
            let src = __wolf_rt_fs_open(ap, al, 0);
            let dst = __wolf_rt_fs_open(bp, bl, 1);
            assert_eq!(__wolf_rt_fs_copy_chunk(src, dst, 64, o), fs_code::OK);
            assert_eq!(rung(), 0, "file to file is copy_file_range");
            // A pipe into the table (the read end, adopted as a File).
            let mut fds = [0i32; 2];
            assert_eq!(libc::pipe(fds.as_mut_ptr()), 0);
            let mut w = std::fs::File::from_raw_fd(fds[1]);
            w.write_all(b"through a pipe\n").unwrap();
            drop(w);
            let rd = std::fs::File::from_raw_fd(fds[0]);
            let pipe_fd = mint_file(rd);
            assert_eq!(__wolf_rt_fs_copy_chunk(pipe_fd, dst, 64, o), fs_code::OK);
            assert_eq!(rung(), 2, "a pipe to a file is splice");
            assert_eq!(__wolf_rt_fs_copy_chunk(pipe_fd, dst, 64, o), fs_code::EOF);
            // An append destination: every kernel rung refuses it.
            let app = __wolf_rt_fs_open(cp, cl, 2);
            let src2 = __wolf_rt_fs_open(ap, al, 0);
            assert_eq!(__wolf_rt_fs_copy_chunk(src2, app, 64, o), fs_code::OK);
            assert_eq!(rung(), RUNG_LOOP, "an append handle is the read/write loop");
            for fd in [src, dst, pipe_fd, app, src2] {
                assert_eq!(__wolf_rt_fs_close(fd), fs_code::OK);
            }
        }
        assert_eq!(std::fs::read(&b).unwrap(), b"rung zero\nthrough a pipe\n");
        assert_eq!(std::fs::read(&c).unwrap(), b"rung zero\n");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// wolf-lang#896 (#642, `[os.fs.copy]`): a write that fails on the
    /// read/write rung loses nothing a seekable source can give back. A
    /// handle opened for reading only is a sink every host refuses, and on
    /// linux every kernel rung refuses it first (`EBADF`), so the write
    /// that fails is the loop's: `io`, `out` 0 (the sink took nothing),
    /// the write's number in `os_error()`, the source put back to 0, and
    /// the next copy into a sink that takes them moves all 17 bytes.
    #[test]
    fn a_failed_copy_write_puts_the_source_back() {
        let dir = scratch("copy-failed-write");
        let a = dir.join("in.txt").display().to_string();
        let r = dir.join("ro.txt").display().to_string();
        let b = dir.join("out.txt").display().to_string();
        std::fs::write(&a, b"alpha\nbeta\ngamma\n").unwrap();
        std::fs::write(&r, b"").unwrap();
        let (ap, al) = pair_of(&a);
        let (rp, rl) = pair_of(&r);
        let (bp, bl) = pair_of(&b);
        let mut out = [0i64; 1];
        let o = out.as_mut_ptr() as i64;
        unsafe {
            let src = __wolf_rt_fs_open(ap, al, fs_mode::READ);
            let ro = __wolf_rt_fs_open(rp, rl, fs_mode::READ);
            out[0] = -1;
            // The shim answers the host's kind and lowering coarsens a tag
            // the row does not declare to `io` (the module doc): windows
            // refuses this write as `ERROR_ACCESS_DENIED`, `denied` here,
            // and a program reads `io` on every host (`copy_write_lanes`).
            let want = if cfg!(windows) {
                fs_code::DENIED
            } else {
                fs_code::IO
            };
            assert_eq!(__wolf_rt_fs_copy_chunk(src, ro, 262_144, o), want);
            assert_eq!(out[0], 0, "the sink took nothing");
            assert_ne!(__wolf_rt_os_error(), 0, "the write's number is kept");
            #[cfg(target_os = "linux")]
            assert_eq!(
                COPY_RUNG.with(core::cell::Cell::get).2,
                RUNG_LOOP,
                "every kernel rung refused the pairing"
            );
            assert_eq!(__wolf_rt_fs_tell(src, o), fs_code::OK);
            assert_eq!(out[0], 0, "the source was put back by all 17 bytes");
            let dst = __wolf_rt_fs_open(bp, bl, fs_mode::WRITE);
            assert_eq!(__wolf_rt_fs_copy_chunk(src, dst, 262_144, o), fs_code::OK);
            assert_eq!(out[0], 17, "a retry meets every byte");
            for fd in [src, ro, dst] {
                assert_eq!(__wolf_rt_fs_close(fd), fs_code::OK);
            }
        }
        assert_eq!(std::fs::read(&b).unwrap(), b"alpha\nbeta\ngamma\n");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// wolf-lang#896 (#642): t06's witness at the runtime — a 17-byte file into
    /// `/dev/full` refuses `copy_file_range`, `sendfile` and `splice` and
    /// fails on the loop's write with `ENOSPC`; the source stays at 0,
    /// and so it does on the second call, which the remembered rung sends
    /// straight to the loop.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_copy_into_dev_full_keeps_its_bytes() {
        let dir = scratch("copy-dev-full");
        let a = dir.join("in.txt").display().to_string();
        std::fs::write(&a, b"alpha\nbeta\ngamma\n").unwrap();
        let (ap, al) = pair_of(&a);
        let (fp, fl) = pair_of("/dev/full");
        let mut out = [0i64; 1];
        let o = out.as_mut_ptr() as i64;
        unsafe {
            let src = __wolf_rt_fs_open(ap, al, fs_mode::READ);
            let full = __wolf_rt_fs_open(fp, fl, fs_mode::WRITE);
            assert!(full >= FIRST_HANDLE as i64, "/dev/full opens");
            for call in 0..2 {
                out[0] = -1;
                assert_eq!(__wolf_rt_fs_copy_chunk(src, full, 262_144, o), fs_code::IO);
                assert_eq!(out[0], 0, "call {call}: the sink took nothing");
                assert_eq!(__wolf_rt_os_error(), i64::from(libc::ENOSPC));
                assert_eq!(COPY_RUNG.with(core::cell::Cell::get).2, RUNG_LOOP);
                assert_eq!(__wolf_rt_fs_tell(src, o), fs_code::OK);
                assert_eq!(out[0], 0, "call {call}: nothing read is lost");
            }
            for fd in [src, full] {
                assert_eq!(__wolf_rt_fs_close(fd), fs_code::OK);
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// wolf-lang#896 (#642): a sink that takes PART of the chunk. A non-blocking
    /// pipe with one page free takes 4 KiB of a 10,000-byte chunk and then
    /// answers `EAGAIN`: the call is `io` with the count the sink took in
    /// `out`, and the source stands exactly past that count — put back by
    /// the shortfall, not by the whole read. (The loop rung is seeded for
    /// the pair: a file into a pipe is `splice` on linux.)
    #[cfg(target_os = "linux")]
    #[test]
    fn a_partial_copy_write_puts_back_only_the_shortfall() {
        use std::io::Read as _;
        use std::os::fd::FromRawFd as _;
        let dir = scratch("copy-partial-write");
        let a = dir.join("in.bin").display().to_string();
        let bytes: Vec<u8> = (0..=255u8).cycle().take(10_000).collect();
        std::fs::write(&a, &bytes).unwrap();
        let (ap, al) = pair_of(&a);
        let mut out = [0i64; 1];
        let o = out.as_mut_ptr() as i64;
        unsafe {
            let mut fds = [0i32; 2];
            assert_eq!(libc::pipe(fds.as_mut_ptr()), 0);
            let fl = libc::fcntl(fds[1], libc::F_GETFL);
            assert_eq!(libc::fcntl(fds[1], libc::F_SETFL, fl | libc::O_NONBLOCK), 0);
            let page = [0u8; 4096];
            while libc::write(fds[1], page.as_ptr().cast(), page.len()) > 0 {}
            let mut rd = std::fs::File::from_raw_fd(fds[0]);
            let mut sink = [0u8; 4096];
            rd.read_exact(&mut sink).unwrap();
            let src = __wolf_rt_fs_open(ap, al, fs_mode::READ);
            let dst = mint_file(std::fs::File::from_raw_fd(fds[1]));
            COPY_RUNG.with(|c| c.set((src, dst, RUNG_LOOP)));
            out[0] = -1;
            assert_eq!(__wolf_rt_fs_copy_chunk(src, dst, 10_000, o), fs_code::IO);
            let took = out[0];
            assert!(
                (1..10_000).contains(&took),
                "the sink took part of the chunk: {took}"
            );
            assert_eq!(__wolf_rt_os_error(), i64::from(libc::EAGAIN));
            assert_eq!(__wolf_rt_fs_tell(src, o), fs_code::OK);
            assert_eq!(out[0], took, "the source stands past what was written");
            for fd in [src, dst] {
                assert_eq!(__wolf_rt_fs_close(fd), fs_code::OK);
            }
            drop(rd);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// wolf-lang#637 (#625, `[os.fs.stat]`): the record of a regular file — 20
    /// words, the first three `fs_fstat`'s, every unix word answered and
    /// agreeing with std's own metadata; `fs_stat` and `fs_lstat` agree
    /// on a file that is not a link; a missing path is `not_found`.
    #[test]
    fn stat_record_of_a_file() {
        let dir = scratch("stat_record");
        let f = dir.join("f.bin");
        std::fs::write(&f, b"12345").unwrap();
        let fs_ = f.display().to_string();
        let (fp, fl) = pair_of(&fs_);
        let mut out = [0i64; 1];
        let o = out.as_mut_ptr() as i64;
        unsafe {
            assert_eq!(__wolf_rt_fs_stat_record(fp, fl, 1, o), fs_code::OK);
            let st = crate::list::i64_elems(out[0]).expect("List[int]").to_vec();
            assert_eq!(st.len(), stat_word::WORDS);
            assert_eq!(st[stat_word::KIND], stat_kind::FILE);
            assert_eq!(st[stat_word::SIZE], 5);
            assert_eq!(__wolf_rt_fs_stat_record(fp, fl, 0, o), fs_code::OK);
            let lst = crate::list::i64_elems(out[0]).expect("List[int]").to_vec();
            assert_eq!(st, lst, "a file that is not a link: stat == lstat");
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt as _;
                let md = std::fs::metadata(&f).unwrap();
                let have = st[stat_word::HAVE];
                for i in 0..18 {
                    assert!(have & (1 << i) != 0, "unix answers word {i}");
                }
                assert_eq!(st[stat_word::MODE], i64::from(md.mode() & 0o7777));
                assert_eq!(st[stat_word::NLINK], md.nlink() as i64);
                assert_eq!(st[stat_word::UID], i64::from(md.uid()));
                assert_eq!(st[stat_word::GID], i64::from(md.gid()));
                assert_eq!(st[stat_word::BLOCKS], md.blocks() as i64);
                assert_eq!(st[stat_word::DEV], md.dev() as i64);
                assert_eq!(st[stat_word::INO], md.ino() as i64);
                assert_eq!(st[stat_word::MTIME_S], md.mtime());
                assert_eq!(st[stat_word::MTIME_NS], md.mtime_nsec());
                assert_eq!(st[stat_word::CTIME_S], md.ctime());
                assert_eq!(
                    st[stat_word::MODIFIED_MS],
                    md.mtime() * 1000 + md.mtime_nsec() / 1_000_000
                );
            }
            #[cfg(windows)]
            {
                let have = st[stat_word::HAVE];
                for i in [
                    stat_word::MODE,
                    stat_word::UID,
                    stat_word::INO,
                    stat_word::CTIME_S,
                ] {
                    assert_eq!(have & (1 << i), 0, "windows refuses word {i} by name");
                    assert_eq!(st[i], 0);
                }
                assert!(have & (1 << stat_word::MTIME_S) != 0);
            }
            let m = dir.join("missing").display().to_string();
            let (mp, ml) = pair_of(&m);
            assert_eq!(__wolf_rt_fs_stat_record(mp, ml, 1, o), fs_code::NOT_FOUND);
            assert_eq!(__wolf_rt_fs_stat_record(mp, ml, 0, o), fs_code::NOT_FOUND);
            assert_eq!(
                __wolf_rt_fs_read_link(fp, fl, o),
                fs_code::INVALID,
                "not a link"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// wolf-lang#637 (#625): a link and its target — `fs_lstat` answers the link
    /// (kind 3, its own size: the target's length in bytes), `fs_stat`
    /// the target; a dangling link is `not_found` to `fs_stat` and a
    /// record to `fs_lstat`; `fs_read_link` hands the target's bytes
    /// back verbatim.
    #[cfg(unix)]
    #[test]
    fn lstat_sees_the_link_and_stat_its_target() {
        let dir = scratch("lstat");
        std::fs::write(dir.join("a"), b"12345").unwrap();
        std::os::unix::fs::symlink("a", dir.join("ln")).unwrap();
        std::os::unix::fs::symlink("nope", dir.join("dangling")).unwrap();
        let mut out = [0i64; 1];
        let o = out.as_mut_ptr() as i64;
        let words =
            |o: &[i64; 1]| unsafe { crate::list::i64_elems(o[0]).expect("List[int]").to_vec() };
        let ln = dir.join("ln").display().to_string();
        let (lp, ll) = pair_of(&ln);
        let dg = dir.join("dangling").display().to_string();
        let (dp, dl) = pair_of(&dg);
        unsafe {
            assert_eq!(__wolf_rt_fs_stat_record(lp, ll, 0, o), fs_code::OK);
            let l = words(&out);
            assert_eq!(
                (l[stat_word::KIND], l[stat_word::SIZE]),
                (stat_kind::LINK, 1)
            );
            assert_eq!(__wolf_rt_fs_stat_record(lp, ll, 1, o), fs_code::OK);
            let t = words(&out);
            assert_eq!(
                (t[stat_word::KIND], t[stat_word::SIZE]),
                (stat_kind::FILE, 5)
            );
            assert_ne!(l[stat_word::INO], t[stat_word::INO], "two inodes");
            assert_eq!(__wolf_rt_fs_stat_record(dp, dl, 1, o), fs_code::NOT_FOUND);
            assert_eq!(__wolf_rt_fs_stat_record(dp, dl, 0, o), fs_code::OK);
            let d = words(&out);
            assert_eq!(
                (d[stat_word::KIND], d[stat_word::SIZE]),
                (stat_kind::LINK, 4)
            );
            assert_eq!(__wolf_rt_fs_read_link(lp, ll, o), fs_code::OK);
            assert_eq!(crate::list::u8_elems(out[0]).expect("List[byte]"), b"a");
            assert_eq!(__wolf_rt_fs_read_link(dp, dl, o), fs_code::OK);
            assert_eq!(crate::list::u8_elems(out[0]).expect("List[byte]"), b"nope");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// wolf-lang#637 (#626, `[os.fs.readdir]`): the listing is the directory's —
    /// no `.`/`..`, every entry with its own kind (a link is 3), and the
    /// name's bytes verbatim, a non-UTF-8 name included (linux: macOS
    /// filesystems refuse to create one).
    #[cfg(unix)]
    #[test]
    fn entries_carry_kinds_and_bytes() {
        let dir = scratch("entries");
        std::fs::create_dir(dir.join("d")).unwrap();
        std::fs::write(dir.join("a"), b"x").unwrap();
        std::os::unix::fs::symlink("a", dir.join("ln")).unwrap();
        let mut want: Vec<(i64, Vec<u8>)> = vec![
            (stat_kind::DIR, b"d".to_vec()),
            (stat_kind::FILE, b"a".to_vec()),
            (stat_kind::LINK, b"ln".to_vec()),
        ];
        if cfg!(target_os = "linux") {
            use std::os::unix::ffi::OsStrExt as _;
            let bad = std::ffi::OsStr::from_bytes(b"bad\xff");
            std::fs::write(dir.join(bad), b"").unwrap();
            want.push((stat_kind::FILE, b"bad\xff".to_vec()));
        }
        let d = dir.display().to_string();
        let (pp, pl) = pair_of(&d);
        let mut out = [0i64; 1];
        let o = out.as_mut_ptr() as i64;
        unsafe {
            assert_eq!(__wolf_rt_fs_read_dir_entries(pp, pl, o), fs_code::OK);
            let heads = crate::list::i64_elems(out[0])
                .expect("List[List[byte]]")
                .to_vec();
            let mut got: Vec<(i64, Vec<u8>)> = heads
                .iter()
                .map(|&h| {
                    let b = crate::list::u8_elems(h).expect("List[byte]");
                    (i64::from(b[0]), b[1..].to_vec())
                })
                .collect();
            // The host's order is the answer; the SET is what this test pins.
            got.sort();
            want.sort();
            assert_eq!(got, want);
            let m = dir.join("missing").display().to_string();
            let (mp, ml) = pair_of(&m);
            assert_eq!(__wolf_rt_fs_read_dir_entries(mp, ml, o), fs_code::NOT_FOUND);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// wolf-lang#637: `split_time` is POSIX's timespec — floored seconds and a
    /// nanosecond part in `0..1e9`, before the epoch too.
    #[test]
    fn split_time_is_a_timespec() {
        use std::time::Duration;
        // Steps of 100 ns: windows' `SystemTime` counts 100 ns ticks, so a
        // 1 ns step is not representable there (wolf-interp's twin test
        // failed on it: run 37964240513, windows smoke job 113936042378).
        assert_eq!(
            split_time(UNIX_EPOCH + Duration::new(5, 700)),
            Some((5, 700))
        );
        assert_eq!(
            split_time(UNIX_EPOCH - Duration::new(0, 100)),
            Some((-1, 999_999_900))
        );
        assert_eq!(split_time(UNIX_EPOCH - Duration::new(2, 0)), Some((-2, 0)));
    }
}
