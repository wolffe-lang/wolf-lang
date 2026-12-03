//! Language-facing filesystem stream adapters. Cursor identities are negative
//! and never reused; file identities remain in their existing positive table.
//! The table lock is released before any directory I/O or cursor-local lock.

use crate::fs::{fs_code, os_error_clear, os_error_set};
use crate::fs_stream_host as host;
use crate::handles::Handles;
use crate::str::view;
use std::sync::{Arc, Mutex};

static STREAMS: Mutex<Handles<Arc<Mutex<Option<host::Directory>>>>> =
    Mutex::new(Handles::starting_at(0));

fn failure(e: host::Failure) -> i64 {
    os_error_set(i64::from(e.errno));
    match e.tag {
        "not_found" => fs_code::NOT_FOUND,
        "denied" => fs_code::DENIED,
        "invalid" => fs_code::INVALID,
        "unsupported" => fs_code::UNSUPPORTED,
        "exists" => fs_code::EXISTS,
        "cross_device" => fs_code::CROSS_DEVICE,
        _ => fs_code::IO,
    }
}
fn key(id: i64) -> Option<i64> {
    id.checked_neg()?.checked_sub(1).filter(|&k| k >= 0)
}
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn cursor(id: i64) -> Option<Arc<Mutex<Option<host::Directory>>>> {
    let id = key(id)?;
    STREAMS
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .get(id)
        .cloned()
}

/// # Safety
/// `pp, pl` is a live string and `out` addresses one writable word.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __wolf_rt_fs_dir_stream_open(pp: i64, pl: i64, out: i64) -> i64 {
    os_error_clear();
    let path = unsafe { view(pp, pl) };
    if path.as_bytes().contains(&0) {
        return fs_code::INVALID;
    }
    let d = match host::Directory::open(path) {
        Ok(d) => d,
        Err(e) => return failure(e),
    };
    let id = STREAMS
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .insert(Arc::new(Mutex::new(Some(d))));
    unsafe { crate::str::write_word(out, -id - 1) };
    fs_code::OK
}

/// # Safety
/// `out` addresses a flat pair of writable list-header words.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __wolf_rt_fs_dir_stream_next(id: i64, out: i64) -> i64 {
    os_error_clear();
    if !host::SUPPORTED {
        return fs_code::UNSUPPORTED;
    }
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        use std::os::fd::AsRawFd;
        let Some(shared) = cursor(id) else {
            return fs_code::INVALID;
        };
        let mut guard = shared.lock().unwrap_or_else(|p| p.into_inner());
        let Some(d) = guard.as_mut() else {
            return fs_code::INVALID;
        };
        let mut name = match d.next_name() {
            Ok(Some(n)) => n,
            Ok(None) => return fs_code::EOF,
            Err(e) => return failure(e),
        };
        if name.try_reserve_exact(1).is_err() {
            return fs_code::IO;
        }
        name.push(0);
        let c = match std::ffi::CStr::from_bytes_with_nul(&name) {
            Ok(c) => c,
            Err(_) => return fs_code::IO,
        };
        let record = match crate::fs_at::stream_record(d.file().as_raw_fd(), c) {
            Ok(Some(r)) => r,
            Ok(None) => return fs_code::IO,
            Err(e) => return failure(host::Failure::host(e)),
        };
        drop(guard);
        name.pop();
        let words = crate::list::new_list(8);
        for word in record {
            crate::list::push_int(words, word);
        }
        unsafe {
            crate::fs::write_bytes_list(out, &name);
            crate::str::write_word(out + 8, words as i64);
        }
        fs_code::OK
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = (id, out);
        fs_code::UNSUPPORTED
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn __wolf_rt_fs_dir_stream_close(id: i64) -> i64 {
    os_error_clear();
    if !host::SUPPORTED {
        return fs_code::UNSUPPORTED;
    }
    let Some(key) = key(id) else {
        return fs_code::INVALID;
    };
    let Some(shared) = STREAMS
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .remove(key)
    else {
        return fs_code::INVALID;
    };
    let Some(d) = shared.lock().unwrap_or_else(|p| p.into_inner()).take() else {
        return fs_code::INVALID;
    };
    match d.close() {
        Ok(()) => fs_code::OK,
        Err(e) => failure(e),
    }
}

/// # Safety
/// `pp, pl` is a live string. Boolean words are exactly zero or one.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __wolf_rt_fs_open_regular(
    pp: i64,
    pl: i64,
    read: i64,
    write: i64,
    create: i64,
    truncate: i64,
    append: i64,
    exclusive: i64,
    nofollow: i64,
    mode: i64,
) -> i64 {
    os_error_clear();
    let bits = [read, write, create, truncate, append, exclusive, nofollow];
    if bits.iter().any(|&n| n != 0 && n != 1) {
        return -fs_code::INVALID;
    }
    let opts = match host::RegularOptions::new(bits.map(|n| n != 0), mode) {
        Ok(o) => o,
        Err(e) => return -failure(e),
    };
    let path = unsafe { view(pp, pl) };
    if path.as_bytes().contains(&0) {
        return -fs_code::INVALID;
    }
    match host::open_regular(path, opts) {
        Ok(f) => crate::fs::mint_file(f),
        Err(e) => -failure(e),
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn __wolf_rt_fs_set_times_fd(fd: i64, as_: i64, an: i64, ms: i64, mn: i64) -> i64 {
    os_error_clear();
    let times = [(as_, an), (ms, mn)];
    let pax = crate::host::name() == "pax";
    if let Err(e) = host::time_shape(times, pax) {
        return failure(e);
    }
    if !host::SUPPORTED {
        return fs_code::UNSUPPORTED;
    }
    match crate::fs::with_handle(fd, |f| host::set_times(f, times)) {
        None => fs_code::IO,
        Some(Ok(())) => fs_code::OK,
        Some(Err(e)) => failure(e),
    }
}

/// # Safety
/// Both pointer/length pairs are live strings.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __wolf_rt_fs_rename_noreplace(fp: i64, fl: i64, tp: i64, tl: i64) -> i64 {
    os_error_clear();
    let from = unsafe { view(fp, fl) };
    let to = unsafe { view(tp, tl) };
    if from.as_bytes().contains(&0) || to.as_bytes().contains(&0) {
        return fs_code::INVALID;
    }
    match host::rename_noreplace(from, to, crate::host::name() == "pax") {
        Ok(()) => fs_code::OK,
        Err(e) => failure(e),
    }
}
