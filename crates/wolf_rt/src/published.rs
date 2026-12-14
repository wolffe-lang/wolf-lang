//! wolf-lang#1273 (`[abi.native.host]`, spec/04-abi.md): the two runtime
//! entries published for a second implementation, `env_args` and
//! `fs_read_text`, under the contract `host1`.
//!
//! Every other entry of this crate stays internal until v1. These two are
//! thin wrappers over the internal entries the compiler's own lowering
//! calls, so the internal shapes can change while these keep theirs:
//!
//! - [`__wolf_rt_host1_env_args`] forwards to [`crate::os::__wolf_rt_env_args`]:
//!   a `List[str]` header in the ambient region, trapping
//!   `argument-utf8` itself.
//! - [`__wolf_rt_host1_fs_read_text`] returns its answer as two words
//!   instead of writing a caller's slot, and answers exactly the four tags
//!   of [`host1_tag`]: the fs family's other codes coarsen to `io`, as the
//!   lowering coarsens them for a row without them.
//!
//! A change to what either entry does is a new contract under a new name
//! (`host2`), never an edit here (`[abi.native.unstable]`).

use core::ffi::c_void;

use crate::fs::{__wolf_rt_fs_read_text, fs_code, os_error_clear};

/// `[abi.native.host.fs_read_text]` item 4: the failure tags, the same for
/// every caller.
pub mod host1_tag {
    pub const NOT_FOUND: i64 = 1;
    pub const DENIED: i64 = 2;
    pub const IO: i64 = 3;
    pub const UTF8: i64 = 4;
}

/// `wolf_host1_text`: the text (`ptr` not null, `word` its length) or a
/// failure (`ptr` null, `word` its tag).
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Host1Text {
    pub ptr: *const u8,
    pub word: i64,
}

impl Host1Text {
    fn failed(tag: i64) -> Self {
        Self {
            ptr: core::ptr::null(),
            word: tag,
        }
    }
}

/// `[abi.native.host.env_args]`: `env_args() -> List[str]`, the recorded
/// argv after argv[0], in the ambient region; traps `argument-utf8` at the
/// first argument that is not UTF-8.
#[unsafe(no_mangle)]
pub extern "C" fn __wolf_rt_host1_env_args() -> *mut c_void {
    crate::os::__wolf_rt_env_args() as *mut c_void
}

/// Not in the chapter.
#[unsafe(no_mangle)]
pub extern "C" fn __wolf_rt_host1_env_args_bytes() -> *mut c_void {
    crate::os::__wolf_rt_env_args_bytes() as *mut c_void
}

/// `[abi.native.host.fs_read_text]`: `fs_read_text(str) -> str ! {denied,
/// io, not_found, utf8}`, the text in the process root.
///
/// Input no wolf `str` can be (a negative length, a null pointer with a
/// length, bytes that are not UTF-8) answers `io` with the task's error word
/// 0, decided before the host is asked, as a NUL in the path is.
///
/// # Safety
///
/// When `path_len` is above 0 and `path` is not null, `path` addresses
/// `path_len` readable bytes for the call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __wolf_rt_host1_fs_read_text(path: *const u8, path_len: i64) -> Host1Text {
    os_error_clear();
    if path_len < 0 || (path.is_null() && path_len > 0) {
        return Host1Text::failed(host1_tag::IO);
    }
    let bytes: &[u8] = if path_len == 0 {
        &[]
    } else {
        // SAFETY: the caller's contract, `path_len` readable bytes at `path`.
        unsafe { core::slice::from_raw_parts(path, path_len as usize) }
    };
    if core::str::from_utf8(bytes).is_err() {
        return Host1Text::failed(host1_tag::IO);
    }
    let mut out = [0i64; 2];
    // SAFETY: `bytes` is a UTF-8 pair (empty when `path_len` is 0) and
    // `out` is 16 writable bytes.
    let code =
        unsafe { __wolf_rt_fs_read_text(bytes.as_ptr() as i64, path_len, out.as_mut_ptr() as i64) };
    match code {
        fs_code::OK => {
            let ptr = out[0] as *const u8;
            // The root arena answers a distinct pointer for every request,
            // the empty one included, so success is never a null `ptr`.
            debug_assert!(!ptr.is_null());
            Host1Text { ptr, word: out[1] }
        }
        fs_code::NOT_FOUND => Host1Text::failed(host1_tag::NOT_FOUND),
        fs_code::DENIED => Host1Text::failed(host1_tag::DENIED),
        fs_code::UTF8 => Host1Text::failed(host1_tag::UTF8),
        _ => Host1Text::failed(host1_tag::IO),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs::__wolf_rt_os_error;

    fn read(path: &[u8]) -> (Host1Text, i64) {
        // SAFETY: a live slice.
        let t = unsafe { __wolf_rt_host1_fs_read_text(path.as_ptr(), path.len() as i64) };
        (t, __wolf_rt_os_error())
    }

    fn text(t: Host1Text) -> &'static [u8] {
        assert!(!t.ptr.is_null(), "a failure, tag {}", t.word);
        // SAFETY: a success answers `word` bytes at `ptr`, alive for the process.
        unsafe { core::slice::from_raw_parts(t.ptr, t.word as usize) }
    }

    fn dir(name: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("wolf-rt-host1-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).expect("mkdir");
        d
    }

    fn path_of(p: &std::path::Path) -> Vec<u8> {
        p.to_str().expect("a UTF-8 temp path").as_bytes().to_vec()
    }

    #[test]
    fn a_success_answers_the_text_and_clears_the_word() {
        let d = dir("ok");
        std::fs::write(d.join("data.txt"), "h\u{e9}llo\nwolf\n").expect("write");
        std::fs::write(d.join("empty.txt"), "").expect("write");
        let _ = read(&path_of(&d.join("missing")));
        let (t, word) = read(&path_of(&d.join("data.txt")));
        assert_eq!(
            (text(t), t.word, word),
            ("h\u{e9}llo\nwolf\n".as_bytes(), 12, 0)
        );
        let (e, word) = read(&path_of(&d.join("empty.txt")));
        assert!(!e.ptr.is_null(), "an empty file is a success");
        assert_eq!((e.word, word), (0, 0));
        let (again, _) = read(&path_of(&d.join("data.txt")));
        assert_ne!(again.ptr, t.ptr, "every call answers fresh storage");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn tags_are_the_contract_numbers() {
        let d = dir("tags");
        std::fs::write(d.join("bad.txt"), [0xff, 0xfe, 0x41, 0x0a]).expect("write");
        std::fs::write(d.join("plain"), "x").expect("write");
        std::fs::create_dir_all(d.join("tree")).expect("mkdir");
        let failed = |p: &[u8]| {
            let (t, word) = read(p);
            assert!(t.ptr.is_null(), "{} read", String::from_utf8_lossy(p));
            (t.word, word)
        };
        assert_eq!(failed(&path_of(&d.join("missing"))).0, host1_tag::NOT_FOUND);
        assert_eq!(failed(&path_of(&d.join("bad.txt"))), (host1_tag::UTF8, 0));
        assert_eq!(failed(b"plain\0x"), (host1_tag::IO, 0));
        // The clause's table is Linux's and macOS's: windows refuses a
        // directory's open and names a path through a file as missing.
        if cfg!(unix) {
            assert_eq!(failed(&path_of(&d.join("tree"))).0, host1_tag::IO);
            assert_eq!(failed(&path_of(&d.join("plain/x"))).0, host1_tag::IO);
        }
        assert_eq!(
            (
                host1_tag::NOT_FOUND,
                host1_tag::DENIED,
                host1_tag::IO,
                host1_tag::UTF8
            ),
            (1, 2, 3, 4)
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn input_no_str_can_be_is_io_decided_before_the_host() {
        let _ = read(b"no-such-file-for-host1");
        assert_ne!(__wolf_rt_os_error(), 0, "the missing read set the word");
        assert_eq!(read(b"\xff"), (Host1Text::failed(host1_tag::IO), 0));
        let _ = read(b"no-such-file-for-host1");
        // SAFETY: a negative length and a null pointer are answered without a read.
        let neg = unsafe { __wolf_rt_host1_fs_read_text(b"x".as_ptr(), -1) };
        assert_eq!(
            (neg, __wolf_rt_os_error()),
            (Host1Text::failed(host1_tag::IO), 0)
        );
        let _ = read(b"no-such-file-for-host1");
        // SAFETY: as above.
        let null = unsafe { __wolf_rt_host1_fs_read_text(core::ptr::null(), 5) };
        assert_eq!(
            (null, __wolf_rt_os_error()),
            (Host1Text::failed(host1_tag::IO), 0)
        );
        // SAFETY: the empty path; a null pointer is allowed with length 0.
        let empty = unsafe { __wolf_rt_host1_fs_read_text(core::ptr::null(), 0) };
        assert_eq!(empty, Host1Text::failed(host1_tag::NOT_FOUND));
    }
}
